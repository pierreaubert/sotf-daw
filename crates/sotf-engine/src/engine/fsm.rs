//! Pure, clock-injected Sans-I/O `ManagerKernel` state machine for `sotf-engine`.
//!
//! `ManagerKernel` is the single authoritative Mealy reducer for the manager thread:
//!
//! `ManagerKernel::step(&mut self, input: ManagerInput, now: EngineTime) -> Vec<ManagerEffect>`
//!
//! Design properties:
//! - **Zero I/O, zero locks, zero sleeps, zero `Instant::now()`**: all wall-clock or
//!   virtual timestamps arrive via [`EngineTime`].
//! - **Non-blocking `InFlightTransaction` state machine (Option A)**: replaces all
//!   blocking `wait_for_*` loops with explicit transaction states and [`EngineTime`]
//!   deadlines (`next_deadline(&self) -> Option<EngineTime>`), while serializing normal
//!   client commands in strict FIFO order and allowing `ManagerCommand::Shutdown` to
//!   preempt any in-flight wait immediately.
//! - **Two-step SEND-OK dispatch**: `flushes_sent` and `decoder_attempt` advance **iff**
//!   the shell confirms `DispatchOutcome { result: Ok(()) }`, while `playback_epoch`
//!   advances **iff** a `Play`/`PlayAt` (or seek-reopen) decoder ACK succeeds.
//! - **Single projection**: [`ManagerKernel::project_engine_state`] is the authoritative
//!   builder of [`AudioEngineState`].

use crate::decoder::AudioSource;
use crate::engine::kernel::EngineTime;
use crate::engine::manager_thread::config_update_metrics::ConfigUpdateMetrics;
use crate::engine::manager_thread::consts::{
    DECODER_COMMAND_TIMEOUT_MS, MAX_CONFIG_QUEUE_SIZE, PLAYBACK_STOP_ACK_TIMEOUT_MS,
    PROCESSING_COMMAND_TIMEOUT_MS, SEEKING_DISPLAY_TIMEOUT_MS,
};
use crate::engine::manager_thread::error::ConfigError;
use crate::engine::manager_thread::estimate::{
    estimate_graph_update_timeout, estimate_update_timeout,
};
pub use crate::engine::manager_thread::types::ConfigUpdatePriority;
use crate::engine::manager_thread::validate::validate_plugin_configs;
pub use crate::engine::worker_death::WorkerDeathKind;
use crate::engine::worker_death::{POISON_REFUSAL, poison_refuses_command};
use crate::engine::{
    AudioEngineState, DecodeAttempt, DecoderAsyncError, DecoderCommand, DecoderResponse,
    DsdOutputMode, DsdOutputStatus, EngineConfig, EngineOversamplingPolicy,
    IsolatedExternalPluginWorkerStatus, ManagerCommand, ManagerResponse, NetworkEndpointConfig,
    NetworkEndpointStatus, OutputAccessMode, OutputAccessStatus, PlaybackCommand,
    PlaybackConfiguration, PlaybackState, PlaybackStopAck, PluginBuildDiagnostic,
    PluginBuildTarget, PluginConfig, PluginGraphConfig, PreparedHostUpdate, ProcessingCommand,
    ProcessingResponse, StreamMetadata, ThreadEvent, apply_stop_ack, plan_engine_features,
};
use sotf_plugins::PluginHost;
use sotf_plugins::plugin_linear_phase_eq::dynamic_host::LinearPhaseEqControlHandle;
use sotf_plugins::plugin_linear_phase_eq::{BandConfig, LinearPhaseEqPlugin};
use std::any::Any;
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Timeout for asynchronous plugin-host construction on a builder worker thread.
pub const HOST_BUILD_TIMEOUT: Duration = Duration::from_secs(10);

/// Timeout for playback stream reconfiguration before cancellation is attempted.
pub const PLAYBACK_RECONFIGURE_TIMEOUT: Duration = Duration::from_secs(5);

/// Timeout for `GetPluginData` / `LinearPhaseEq*` handle round-trips.
pub const PLUGIN_DATA_TIMEOUT: Duration = Duration::from_millis(100);

/// Maximum automatic rebuild retries when a prepared host snapshot becomes stale before commit.
pub const MAX_STALE_HOST_UPDATE_RETRIES: usize = 2;

/// Interval between isolated external plugin worker status polls.
pub const EXTERNAL_WORKER_MAINTENANCE_INTERVAL: Duration = Duration::from_millis(1000);

/// Top-level lifecycle of [`ManagerKernel`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerLifecycle {
    Running,
    ShuttingDown { reply_id: Option<u64> },
    Terminated,
}

/// Static configuration parameters captured at engine creation.
#[derive(Clone, Debug)]
pub struct ManagerStaticConfig {
    pub driver_mode: bool,
    pub input_sample_rate: u32,
    pub input_channels: usize,
    pub max_output_channels: usize,
    pub oversampling_policy: EngineOversamplingPolicy,
    pub max_block_frames: Option<usize>,
    pub latency_compensation_enabled: bool,
    pub output_access_mode: OutputAccessMode,
    pub dsd_output_mode: DsdOutputMode,
    pub dsd_output_status: DsdOutputStatus,
    pub network_endpoint: NetworkEndpointConfig,
    pub network_endpoint_status: NetworkEndpointStatus,
    pub has_config_path: bool,
    pub external_worker_maintenance: bool,
    /// Optional wall-clock origin used only to project `AudioEngineState::seeking_since`.
    pub clock_origin: Option<Instant>,
    #[cfg(feature = "test-util")]
    pub lab_pcm_probe: Option<Arc<crate::lab_pcm::LabPcmProbe>>,
}

impl Default for ManagerStaticConfig {
    fn default() -> Self {
        Self::from_engine_config(&EngineConfig::default())
    }
}

impl ManagerStaticConfig {
    #[must_use]
    pub fn from_engine_config(config: &EngineConfig) -> Self {
        let feature_plan = plan_engine_features(config);
        Self {
            driver_mode: config.driver_mode,
            input_sample_rate: config.output_sample_rate,
            input_channels: config.input_channels,
            max_output_channels: config.output_channels,
            oversampling_policy: config.oversampling_policy,
            max_block_frames: Some(config.frame_size),
            latency_compensation_enabled: config.latency_compensation.is_enabled(),
            output_access_mode: config.output_access,
            dsd_output_mode: config.dsd_output,
            dsd_output_status: feature_plan.dsd_output.status,
            network_endpoint: config.network_endpoint.clone(),
            network_endpoint_status: feature_plan.network_endpoint.status,
            has_config_path: config.config_path.is_some(),
            external_worker_maintenance: false,
            clock_origin: None,
            #[cfg(feature = "test-util")]
            lab_pcm_probe: None,
        }
    }
}

/// Region A: Transport state and monotonic stream/attempt fences.
#[derive(Clone, Debug, PartialEq)]
pub struct TransportRegion {
    pub playback_state: PlaybackState,
    pub current_source: Option<AudioSource>,
    pub current_file: Option<PathBuf>,
    pub queued_next: Option<AudioSource>,
    pub position: f64,
    pub duration: Option<f64>,
    pub playback_epoch: u64,
    pub flushes_sent: u64,
    pub gen_ahead_events: u64,
    pub decoder_attempt: DecodeAttempt,
    pub seeking: bool,
    pub seeking_started_at: Option<EngineTime>,
    pub seeking_deadline: Option<EngineTime>,
    pub stream_metadata: Option<StreamMetadata>,
}

impl Default for TransportRegion {
    fn default() -> Self {
        Self {
            playback_state: PlaybackState::Stopped,
            current_source: None,
            current_file: None,
            queued_next: None,
            position: 0.0,
            duration: None,
            playback_epoch: 0,
            flushes_sent: 0,
            gen_ahead_events: 0,
            decoder_attempt: 0,
            seeking: false,
            seeking_started_at: None,
            seeking_deadline: None,
            stream_metadata: None,
        }
    }
}

/// Region B: Plugin host topology and output format projection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopologyRegion {
    pub host_generation: u64,
    pub num_channels: usize,
    pub sample_rate: u32,
    pub playback_channels: usize,
    pub processing_bypassed: bool,
    pub plugin_latency_samples: usize,
    pub plugin_build_diagnostics: Vec<PluginBuildDiagnostic>,
}

impl TopologyRegion {
    /// Effective output sample rate accounting for processing bypass.
    #[inline]
    #[must_use]
    pub fn effective_output_rate(&self, input_sample_rate: u32) -> u32 {
        if self.processing_bypassed {
            input_sample_rate
        } else {
            self.sample_rate
        }
    }

    /// Effective playback channel count clamped to configured device capacity.
    #[inline]
    #[must_use]
    pub fn effective_playback_channels(&self, max_output_channels: usize) -> usize {
        effective_playback_channels_for(self.num_channels, max_output_channels)
    }
}

#[inline]
fn effective_output_rate_for(input_sample_rate: u32, host_rate: u32, bypassed: bool) -> u32 {
    if bypassed {
        input_sample_rate
    } else {
        host_rate
    }
}

#[inline]
fn effective_playback_channels_for(host_channels: usize, max_output_channels: usize) -> usize {
    if max_output_channels > 0 {
        host_channels.min(max_output_channels)
    } else {
        host_channels
    }
}

/// Region C: Volume and mute controls.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ControlRegion {
    pub volume: f32,
    pub muted: bool,
}

impl Default for ControlRegion {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
        }
    }
}

/// Region D: Hardware output stream generation, route metadata, and incident receipts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputHealthRegion {
    pub playback_output_generation: u64,
    pub playback_output_device: Option<String>,
    pub output_access_status: OutputAccessStatus,
    pub playback_incident: Option<crate::PlaybackIncident>,
    pub hardware_sample_rate_change: Option<u32>,
}

impl Default for OutputHealthRegion {
    fn default() -> Self {
        Self {
            playback_output_generation: 0,
            playback_output_device: None,
            output_access_status: OutputAccessStatus::Shared,
            playback_incident: None,
            hardware_sample_rate_change: None,
        }
    }
}

/// Region E: Meter latches, callback statistics, and isolated worker snapshots.
#[derive(Clone, Debug, PartialEq)]
pub struct TelemetryRegion {
    pub underruns: u64,
    pub playback_callback_count: u64,
    pub playback_buffer_fill_percent: u64,
    pub playback_stream_error_count: u64,
    pub playback_frames_received: u64,
    pub playback_frames_written: u64,
    pub playback_frames_dropped: u64,
    pub playback_effective_sample_rate: u64,
    pub output_peak_linear: f32,
    pub output_clipping_detected: bool,
    pub playback_peak_max_linear: f32,
    pub peak_record_complete: bool,
    pub isolated_external_plugin_worker_statuses: Vec<IsolatedExternalPluginWorkerStatus>,
}

impl Default for TelemetryRegion {
    fn default() -> Self {
        Self {
            underruns: 0,
            playback_callback_count: 0,
            playback_buffer_fill_percent: 0,
            playback_stream_error_count: 0,
            playback_frames_received: 0,
            playback_frames_written: 0,
            playback_frames_dropped: 0,
            playback_effective_sample_rate: 0,
            output_peak_linear: 0.0,
            output_clipping_detected: false,
            playback_peak_max_linear: 0.0,
            peak_record_complete: true,
            isolated_external_plugin_worker_statuses: Vec::new(),
        }
    }
}

/// Region F: Worker liveness, quarantine, poison status, and `last_error`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HealthRegion {
    pub worker_death_poisoned: bool,
    pub decoder_finished: bool,
    pub processing_finished: bool,
    pub processing_quarantined: bool,
    pub playback_finished: bool,
    pub last_error: Option<String>,
}

/// Queued config reload entry inside [`ConfigQueueRegion`].
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedConfigReload {
    pub plugins: Vec<PluginConfig>,
    pub enqueued_at: EngineTime,
    pub priority: ConfigUpdatePriority,
}

/// Region G: Bounded priority-evicting config reload queue and metrics.
#[derive(Clone, Debug, Default)]
pub struct ConfigQueueRegion {
    pub queue: VecDeque<QueuedConfigReload>,
    pub update_in_progress: bool,
    pub metrics: ConfigUpdateMetrics,
}

impl ConfigQueueRegion {
    pub fn enqueue(
        &mut self,
        plugins: Vec<PluginConfig>,
        priority: ConfigUpdatePriority,
        now: EngineTime,
    ) -> bool {
        if self.queue.len() >= MAX_CONFIG_QUEUE_SIZE {
            let min_idx = self
                .queue
                .iter()
                .enumerate()
                .min_by_key(|(_, u)| u.priority)
                .map(|(i, _)| i);
            if let Some(idx) = min_idx {
                let min_prio = self.queue[idx].priority;
                if priority > min_prio {
                    let dropped = self.queue.remove(idx).unwrap();
                    log::warn!(
                        "[Manager Kernel] Config queue full, dropping {:?} update for {:?}",
                        dropped.priority,
                        priority
                    );
                } else {
                    log::warn!(
                        "[Manager Kernel] Config queue full with higher priority items, rejecting {priority:?}"
                    );
                    self.metrics.record_rejection();
                    return false;
                }
            }
        }
        self.queue.push_back(QueuedConfigReload {
            plugins,
            enqueued_at: now,
            priority,
        });
        self.metrics.update_queue_depth(self.queue.len());
        true
    }

    pub fn clear_pending(&mut self) {
        self.queue.clear();
    }

    #[must_use]
    pub fn can_process_next(&self) -> bool {
        !self.update_in_progress && !self.queue.is_empty()
    }

    pub fn start_processing(&mut self, now: EngineTime) -> Option<Vec<PluginConfig>> {
        if self.update_in_progress {
            return None;
        }
        let update = self.queue.pop_front()?;
        self.update_in_progress = true;
        log::debug!(
            "[Manager Kernel] Starting queued config update (queued for {:?}, {} remaining)",
            now.saturating_duration_since(update.enqueued_at),
            self.queue.len()
        );
        Some(update.plugins)
    }

    pub fn complete_processing(&mut self) {
        self.update_in_progress = false;
    }
}

/// Built plugin host payload returned by an asynchronous host builder or simulator.
pub enum BuiltHostArtifact {
    Real(Box<PluginHost>),
    Simulated {
        output_channels: usize,
        output_sample_rate: u32,
        latency_samples: usize,
    },
}

impl std::fmt::Debug for BuiltHostArtifact {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Real(host) => f
                .debug_struct("BuiltHostArtifact::Real")
                .field("output_channels", &host.output_channels())
                .field("latency_samples", &host.total_latency_samples())
                .finish(),
            Self::Simulated {
                output_channels,
                output_sample_rate,
                latency_samples,
            } => f
                .debug_struct("BuiltHostArtifact::Simulated")
                .field("output_channels", output_channels)
                .field("output_sample_rate", output_sample_rate)
                .field("latency_samples", latency_samples)
                .finish(),
        }
    }
}

/// Specification of a plugin-host build request.
#[derive(Clone, Debug)]
pub enum HostBuildSpec {
    Chain(Vec<PluginConfig>),
    Graph(PluginGraphConfig),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TopologyUpdateOrigin {
    DirectChain { reply_id: u64 },
    DirectGraph { reply_id: u64 },
    QueuedReload,
}

impl TopologyUpdateOrigin {
    fn reply_id(self) -> Option<u64> {
        match self {
            Self::DirectChain { reply_id } | Self::DirectGraph { reply_id } => Some(reply_id),
            Self::QueuedReload => None,
        }
    }

    fn records_chain_metrics(self) -> bool {
        matches!(self, Self::DirectChain { .. } | Self::QueuedReload)
    }

    fn is_queued_reload(self) -> bool {
        matches!(self, Self::QueuedReload)
    }
}

#[derive(Clone, Debug)]
enum LinearPhaseEqOp {
    Request {
        band_index: usize,
        new_band: BandConfig,
    },
    Cancel,
    Status,
}

#[derive(Clone, Debug)]
enum QueuedNextMutation {
    Set(Option<AudioSource>),
}

#[derive(Clone, Copy, Debug)]
enum ReconfigureOrigin {
    Bypass {
        reply_id: u64,
        bypassed: bool,
    },
    SetParameter {
        reply_id: u64,
    },
    Topology {
        origin: TopologyUpdateOrigin,
        output_channels: usize,
        output_sample_rate: u32,
        latency_samples: usize,
        commit_started_at: EngineTime,
    },
}

impl ReconfigureOrigin {
    fn reply_id(self) -> Option<u64> {
        match self {
            Self::Bypass { reply_id, .. } | Self::SetParameter { reply_id } => Some(reply_id),
            Self::Topology { origin, .. } => origin.reply_id(),
        }
    }
}

/// Explicit non-blocking transaction currently in flight inside [`ManagerKernel`].
#[derive(Debug)]
enum InFlightTransaction {
    // ---- Play / PlayAt / Seek-reopen ----
    DispatchingPlay {
        reply_id: u64,
        op_id: u64,
        source: AudioSource,
        position: f64,
        is_play_at: bool,
        is_seek_reopen: bool,
        attempt: DecodeAttempt,
    },
    OpeningDecoder {
        reply_id: u64,
        op_id: u64,
        source: AudioSource,
        position: f64,
        is_play_at: bool,
        is_seek_reopen: bool,
        attempt: DecodeAttempt,
        deadline: EngineTime,
    },
    DispatchingPlayResume {
        reply_id: u64,
        op_id: u64,
        source: AudioSource,
        position: f64,
        is_play_at: bool,
        is_seek_reopen: bool,
        epoch: u64,
    },

    // ---- Pause ----
    DispatchingPausePlayback {
        reply_id: u64,
        op_id: u64,
    },
    DispatchingPauseDecoder {
        reply_id: u64,
        op_id: u64,
        rollback_epoch: u64,
    },
    PausingDecoder {
        reply_id: u64,
        op_id: u64,
        rollback_epoch: u64,
        deadline: EngineTime,
    },

    // ---- Resume ----
    DispatchingResumeDecoder {
        reply_id: u64,
        op_id: u64,
    },
    ResumingDecoder {
        reply_id: u64,
        op_id: u64,
        deadline: EngineTime,
    },
    DispatchingResumePlayback {
        reply_id: u64,
        op_id: u64,
    },

    // ---- Seek ----
    DispatchingSeek {
        reply_id: u64,
        op_id: u64,
        position: f64,
        saw_seek_complete: bool,
    },
    SeekingDecoder {
        reply_id: u64,
        op_id: u64,
        position: f64,
        saw_seek_complete: bool,
        deadline: EngineTime,
    },

    // ---- QueueNext / CancelNext ----
    DispatchingSimpleDecoder {
        reply_id: u64,
        op_id: u64,
        queued_next_update: QueuedNextMutation,
    },
    AwaitingSimpleDecoderAck {
        reply_id: u64,
        op_id: u64,
        queued_next_update: QueuedNextMutation,
        deadline: EngineTime,
    },

    // ---- Stop ----
    DispatchingStopDecoder {
        reply_id: u64,
        op_id: u64,
    },
    StoppingDecoder {
        reply_id: u64,
        op_id: u64,
        deadline: EngineTime,
    },
    DispatchingStopPlayback {
        reply_id: u64,
        stop_id: u64,
        decoder_err: Option<String>,
    },
    StoppingPlayback {
        reply_id: u64,
        stop_id: u64,
        decoder_err: Option<String>,
        deadline: EngineTime,
    },

    // ---- Processing commands (SetVolume, Bypass, SetParameter, Fire-and-forget) ----
    DispatchingFireAndForgetProcessing {
        reply_id: u64,
        op_id: u64,
    },
    DispatchingVolumeProcessing {
        reply_id: u64,
        op_id: u64,
        volume: f32,
    },
    SyncingVolumeProcessing {
        reply_id: u64,
        op_id: u64,
        volume: f32,
        reconciling: bool,
        awaiting_cancel: bool,
        deadline: EngineTime,
        reconciliation_deadline: EngineTime,
    },
    DispatchingBypassProcessing {
        reply_id: u64,
        op_id: u64,
        bypass: bool,
    },
    SyncingBypassProcessing {
        reply_id: u64,
        op_id: u64,
        bypass: bool,
        reconciling: bool,
        awaiting_cancel: bool,
        deadline: EngineTime,
        reconciliation_deadline: EngineTime,
    },
    DispatchingParameterProcessing {
        reply_id: u64,
        op_id: u64,
    },
    SyncingParameterProcessing {
        reply_id: u64,
        op_id: u64,
        reconciling: bool,
        awaiting_cancel: bool,
        deadline: EngineTime,
        reconciliation_deadline: EngineTime,
    },

    // ---- GetPluginData & LinearPhaseEq* ----
    DispatchingPluginData {
        reply_id: u64,
        op_id: u64,
        plugin_index: usize,
        lpeq_op: Option<LinearPhaseEqOp>,
    },
    FetchingPluginData {
        reply_id: u64,
        op_id: u64,
        plugin_index: usize,
        lpeq_op: Option<LinearPhaseEqOp>,
        deadline: EngineTime,
    },

    // ---- ReloadConfig ----
    LoadingConfigFile {
        reply_id: u64,
        op_id: u64,
    },

    // ---- Async Host Build -> Commit -> Reconfigure ----
    BuildingHost {
        origin: TopologyUpdateOrigin,
        build_id: u64,
        spec: HostBuildSpec,
        retry_count: usize,
        deadline: EngineTime,
    },
    DispatchingHostCommit {
        origin: TopologyUpdateOrigin,
        op_id: u64,
        spec: HostBuildSpec,
        retry_count: usize,
    },
    CommittingHost {
        origin: TopologyUpdateOrigin,
        op_id: u64,
        generation: u64,
        spec: HostBuildSpec,
        retry_count: usize,
        commit_started_at: EngineTime,
        timeout_ms: u64,
        reconciling: bool,
        awaiting_cancel: bool,
        deadline: EngineTime,
        reconciliation_deadline: EngineTime,
    },
    DispatchingPlaybackReconfigure {
        reconf_id: u64,
        origin: ReconfigureOrigin,
    },
    ReconfiguringPlayback {
        reconf_id: u64,
        origin: ReconfigureOrigin,
        reconciling: bool,
        awaiting_cancel: bool,
        deadline: EngineTime,
    },
}

impl InFlightTransaction {
    fn reply_id(&self) -> Option<u64> {
        match self {
            Self::DispatchingPlay { reply_id, .. }
            | Self::OpeningDecoder { reply_id, .. }
            | Self::DispatchingPlayResume { reply_id, .. }
            | Self::DispatchingPausePlayback { reply_id, .. }
            | Self::DispatchingPauseDecoder { reply_id, .. }
            | Self::PausingDecoder { reply_id, .. }
            | Self::DispatchingResumeDecoder { reply_id, .. }
            | Self::ResumingDecoder { reply_id, .. }
            | Self::DispatchingResumePlayback { reply_id, .. }
            | Self::DispatchingSeek { reply_id, .. }
            | Self::SeekingDecoder { reply_id, .. }
            | Self::DispatchingSimpleDecoder { reply_id, .. }
            | Self::AwaitingSimpleDecoderAck { reply_id, .. }
            | Self::DispatchingStopDecoder { reply_id, .. }
            | Self::StoppingDecoder { reply_id, .. }
            | Self::DispatchingStopPlayback { reply_id, .. }
            | Self::StoppingPlayback { reply_id, .. }
            | Self::DispatchingFireAndForgetProcessing { reply_id, .. }
            | Self::DispatchingVolumeProcessing { reply_id, .. }
            | Self::SyncingVolumeProcessing { reply_id, .. }
            | Self::DispatchingBypassProcessing { reply_id, .. }
            | Self::SyncingBypassProcessing { reply_id, .. }
            | Self::DispatchingParameterProcessing { reply_id, .. }
            | Self::SyncingParameterProcessing { reply_id, .. }
            | Self::DispatchingPluginData { reply_id, .. }
            | Self::FetchingPluginData { reply_id, .. }
            | Self::LoadingConfigFile { reply_id, .. } => Some(*reply_id),
            Self::BuildingHost { origin, .. }
            | Self::DispatchingHostCommit { origin, .. }
            | Self::CommittingHost { origin, .. } => origin.reply_id(),
            Self::DispatchingPlaybackReconfigure { origin, .. }
            | Self::ReconfiguringPlayback { origin, .. } => origin.reply_id(),
        }
    }

    fn deadline(&self) -> Option<EngineTime> {
        match self {
            Self::OpeningDecoder { deadline, .. }
            | Self::PausingDecoder { deadline, .. }
            | Self::ResumingDecoder { deadline, .. }
            | Self::SeekingDecoder { deadline, .. }
            | Self::AwaitingSimpleDecoderAck { deadline, .. }
            | Self::StoppingDecoder { deadline, .. }
            | Self::StoppingPlayback { deadline, .. }
            | Self::FetchingPluginData { deadline, .. }
            | Self::BuildingHost { deadline, .. } => Some(*deadline),
            Self::SyncingVolumeProcessing {
                awaiting_cancel,
                deadline,
                ..
            }
            | Self::SyncingBypassProcessing {
                awaiting_cancel,
                deadline,
                ..
            }
            | Self::SyncingParameterProcessing {
                awaiting_cancel,
                deadline,
                ..
            }
            | Self::CommittingHost {
                awaiting_cancel,
                deadline,
                ..
            } => (!*awaiting_cancel).then_some(*deadline),
            Self::ReconfiguringPlayback {
                reconciling,
                awaiting_cancel,
                deadline,
                ..
            } => (!*reconciling && !*awaiting_cancel).then_some(*deadline),
            _ => None,
        }
    }

    fn holds_async_decoder_errors(&self) -> bool {
        matches!(
            self,
            Self::DispatchingPlay { .. }
                | Self::OpeningDecoder { .. }
                | Self::DispatchingSeek { .. }
                | Self::SeekingDecoder { .. }
        )
    }
}

/// Inputs accepted by [`ManagerKernel::step`].
#[allow(
    clippy::large_enum_variant,
    reason = "control-thread kernel input mirrors ManagerCommand and ThreadEvent without extra heap indirection"
)]
#[derive(Debug)]
pub enum ManagerInput {
    Command {
        id: u64,
        command: ManagerCommand,
    },
    CommandChannelDisconnected,
    ShutdownComplete,
    ThreadEvent(ThreadEvent),
    ThreadEventBatch(Vec<ThreadEvent>),
    DecoderAsyncErrors(Vec<DecoderAsyncError>),
    DispatchOutcome {
        op_id: u64,
        result: Result<(), String>,
    },
    HostCommitDispatched {
        op_id: u64,
        result: Result<u64, String>,
    },
    CancelOutcome {
        op_id: u64,
        cancelled: bool,
    },
    ConfigFileLoaded {
        op_id: u64,
        result: Result<Vec<PluginConfig>, String>,
    },
    WatcherConfigLoaded {
        priority: ConfigUpdatePriority,
        result: Result<Vec<PluginConfig>, String>,
    },
    WatcherShutdownSignal,
    DecoderReply {
        op_id: u64,
        response: DecoderResponse,
    },
    DecoderReplyDisconnected,
    ProcessingReply {
        op_id: u64,
        response: ProcessingResponse,
    },
    ProcessingReplyDisconnected,
    PlaybackStopAck {
        stop_id: u64,
        ack: PlaybackStopAck,
    },
    PlaybackReconfigureReply {
        reconf_id: u64,
        result: Result<PlaybackConfiguration, String>,
    },
    HostBuildCompleted {
        build_id: u64,
        result: Result<(BuiltHostArtifact, Vec<PluginBuildDiagnostic>), PluginBuildDiagnostic>,
    },
    WorkerHealthSnapshot {
        decoder_finished: bool,
        processing_finished: bool,
        processing_quarantined: bool,
        playback_finished: bool,
    },
    WorkerDied {
        worker: &'static str,
        kind: WorkerDeathKind,
        retained_peak: Option<f32>,
    },
    Tick,
}

/// Effects emitted by [`ManagerKernel::step`] for the runtime shell (or `EngineSim`) to execute.
#[allow(
    clippy::large_enum_variant,
    reason = "control-thread effect carries ManagerResponse inline to match ManagerReply"
)]
#[derive(Debug)]
pub enum ManagerEffect {
    Reply {
        id: u64,
        response: ManagerResponse,
    },
    DispatchDecoder {
        op_id: u64,
        command: DecoderCommand,
        counted_flush: bool,
        prepare_pause_flush: bool,
    },
    ValidateAndDispatchQueueNext {
        op_id: u64,
        source: AudioSource,
    },
    SendDecoderBestEffort(DecoderCommand),
    AbandonDecoderOp {
        op_id: u64,
    },
    CancelDecodeAttempt(DecodeAttempt),
    DispatchProcessing {
        op_id: u64,
        command: ProcessingCommand,
    },
    SendProcessingBestEffort(ProcessingCommand),
    DispatchHostCommit {
        op_id: u64,
        update: Box<PreparedHostUpdate>,
    },
    DispatchSimulatedHostCommit {
        op_id: u64,
        expected_output_channels: usize,
        expected_latency_samples: usize,
        output_channels: usize,
        output_sample_rate: u32,
        latency_samples: usize,
    },
    TryCancelProcessingOp {
        op_id: u64,
    },
    CancelAndAbandonProcessingOp {
        op_id: u64,
    },
    TryCancelHostCommit {
        op_id: u64,
        generation: u64,
    },
    InvalidateHostUpdate {
        generation: u64,
    },
    QuarantineProcessing {
        abandon_op_id: u64,
        invalidate_generation: Option<u64>,
    },
    DispatchPlayback {
        op_id: u64,
        command: PlaybackCommand,
    },
    SendPlaybackBestEffort(PlaybackCommand),
    DispatchPlaybackStop {
        stop_id: u64,
    },
    DispatchPlaybackReconfigure {
        reconf_id: u64,
        sample_rate: u32,
        channels: usize,
    },
    TryCancelPlaybackReconfigure {
        reconf_id: u64,
    },
    SpawnHostBuild {
        build_id: u64,
        spec: HostBuildSpec,
        sample_rate: u32,
        input_channels: usize,
        oversampling_policy: EngineOversamplingPolicy,
        max_block_frames: Option<usize>,
    },
    LoadConfigFile {
        op_id: u64,
    },
    ShutdownWorkers {
        reply_id: Option<u64>,
    },
}

impl std::fmt::Debug for ManagerResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ok => write!(f, "Ok"),
            Self::State(s) => f.debug_tuple("State").field(&s.playback_state).finish(),
            Self::Position(p) => f.debug_tuple("Position").field(p).finish(),
            Self::PluginData(_) => write!(f, "PluginData(..)"),
            Self::LinearPhaseEqStatus(st) => {
                f.debug_tuple("LinearPhaseEqStatus").field(st).finish()
            }
            Self::Error(e) => f.debug_tuple("Error").field(e).finish(),
            Self::Shutdown => write!(f, "Shutdown"),
        }
    }
}

/// Authoritative Sans-I/O state machine for the engine manager.
#[derive(Debug)]
pub struct ManagerKernel {
    pub lifecycle: ManagerLifecycle,
    pub cfg: ManagerStaticConfig,
    pub transport: TransportRegion,
    pub topology: TopologyRegion,
    pub control: ControlRegion,
    pub output_health: OutputHealthRegion,
    pub telemetry: TelemetryRegion,
    pub health: HealthRegion,
    pub config_queue: ConfigQueueRegion,

    pending_commands: VecDeque<(u64, ManagerCommand)>,
    in_flight: Option<InFlightTransaction>,
    pending_late_stop_ids: HashSet<u64>,
    pending_async_decoder_errors: Vec<DecoderAsyncError>,
    next_external_worker_maintenance: Option<EngineTime>,
    next_op_id: u64,
    state_dirty: bool,
}

impl ManagerKernel {
    /// Construct a running `ManagerKernel` from [`EngineConfig`] at `now`.
    #[must_use]
    pub fn from_config(config: &EngineConfig, now: EngineTime) -> Self {
        let initial = crate::engine::manager_thread::misc::initial_engine_state_from_config(config);
        let static_cfg = ManagerStaticConfig::from_engine_config(config);
        Self::from_initial_state(initial, static_cfg, now)
    }

    /// Construct a running `ManagerKernel` seeded from an initial [`AudioEngineState`] snapshot.
    #[must_use]
    pub fn from_initial_state(
        initial: AudioEngineState,
        mut cfg: ManagerStaticConfig,
        now: EngineTime,
    ) -> Self {
        #[cfg(feature = "test-util")]
        if cfg.lab_pcm_probe.is_none() {
            cfg.lab_pcm_probe = initial.lab_pcm_probe.clone();
        }
        cfg.network_endpoint = initial.network_endpoint.clone();
        cfg.network_endpoint_status = initial.network_endpoint_status;
        cfg.dsd_output_mode = initial.dsd_output_mode;
        cfg.dsd_output_status = initial.dsd_output_status;
        cfg.output_access_mode = initial.output_access_mode;
        cfg.oversampling_policy = initial.oversampling_policy;
        cfg.latency_compensation_enabled = initial.latency_compensation_enabled;

        let seeking_deadline = initial
            .seeking
            .then(|| now.saturating_add(Duration::from_millis(SEEKING_DISPLAY_TIMEOUT_MS)));
        let next_external_worker_maintenance = cfg
            .external_worker_maintenance
            .then(|| now.saturating_add(EXTERNAL_WORKER_MAINTENANCE_INTERVAL));

        Self {
            lifecycle: ManagerLifecycle::Running,
            cfg,
            transport: TransportRegion {
                playback_state: initial.playback_state,
                current_source: initial.current_source,
                current_file: initial.current_file,
                queued_next: None,
                position: initial.position,
                duration: initial.duration,
                playback_epoch: initial.playback_epoch,
                flushes_sent: initial.flushes_sent,
                gen_ahead_events: initial.gen_ahead_events,
                decoder_attempt: initial.decoder_attempt,
                seeking: initial.seeking,
                seeking_started_at: initial.seeking.then_some(now),
                seeking_deadline,
                stream_metadata: initial.stream_metadata,
            },
            topology: TopologyRegion {
                host_generation: 0,
                num_channels: initial.num_channels,
                sample_rate: initial.sample_rate,
                playback_channels: initial.playback_channels,
                processing_bypassed: initial.processing_bypassed,
                plugin_latency_samples: initial.plugin_latency_samples,
                plugin_build_diagnostics: initial.plugin_build_diagnostics,
            },
            control: ControlRegion {
                volume: initial.volume,
                muted: initial.muted,
            },
            output_health: OutputHealthRegion {
                playback_output_generation: initial.playback_output_generation,
                playback_output_device: initial.playback_output_device,
                output_access_status: initial.output_access_status,
                playback_incident: initial.playback_incident,
                hardware_sample_rate_change: initial.hardware_sample_rate_change,
            },
            telemetry: TelemetryRegion {
                underruns: initial.underruns,
                playback_callback_count: initial.playback_callback_count,
                playback_buffer_fill_percent: initial.playback_buffer_fill_percent,
                playback_stream_error_count: initial.playback_stream_error_count,
                playback_frames_received: initial.playback_frames_received,
                playback_frames_written: initial.playback_frames_written,
                playback_frames_dropped: initial.playback_frames_dropped,
                playback_effective_sample_rate: initial.playback_effective_sample_rate,
                output_peak_linear: initial.output_peak_linear,
                output_clipping_detected: initial.output_clipping_detected,
                playback_peak_max_linear: initial.playback_peak_max_linear,
                peak_record_complete: initial.peak_record_complete,
                isolated_external_plugin_worker_statuses: initial
                    .isolated_external_plugin_worker_statuses,
            },
            health: HealthRegion {
                worker_death_poisoned: initial.worker_death_poisoned,
                decoder_finished: false,
                processing_finished: false,
                processing_quarantined: false,
                playback_finished: false,
                last_error: initial.last_error,
            },
            config_queue: ConfigQueueRegion::default(),
            pending_commands: VecDeque::new(),
            in_flight: None,
            pending_late_stop_ids: HashSet::new(),
            pending_async_decoder_errors: Vec::new(),
            next_external_worker_maintenance,
            next_op_id: 1,
            state_dirty: false,
        }
    }

    /// Whether an application-visible [`AudioEngineState`] field changed since the last
    /// [`Self::take_state_dirty`] call.
    #[inline]
    pub fn take_state_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.state_dirty, false)
    }

    /// Whether no command or background topology update transaction is currently active.
    #[inline]
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.in_flight.is_none() && self.pending_commands.is_empty()
    }

    /// Earliest upcoming timer deadline across in-flight transactions, seeking display
    /// expiry, and periodic external plugin worker maintenance.
    #[must_use]
    pub fn next_deadline(&self) -> Option<EngineTime> {
        if !matches!(self.lifecycle, ManagerLifecycle::Running) {
            return None;
        }
        let tx_deadline = self
            .in_flight
            .as_ref()
            .and_then(InFlightTransaction::deadline);
        let seek_deadline = if self.transport.seeking {
            self.transport.seeking_deadline
        } else {
            None
        };
        EngineTime::earliest(
            EngineTime::earliest(tx_deadline, seek_deadline),
            self.next_external_worker_maintenance,
        )
    }

    /// Project the authoritative [`AudioEngineState`] snapshot for lock-free publication.
    #[must_use]
    pub fn project_engine_state(&self) -> AudioEngineState {
        let seeking_since = if self.transport.seeking {
            match (self.cfg.clock_origin, self.transport.seeking_started_at) {
                (Some(origin), Some(started)) => {
                    Some(origin + Duration::from_nanos(started.as_nanos()))
                }
                _ => None,
            }
        } else {
            None
        };

        AudioEngineState {
            #[cfg(feature = "test-util")]
            lab_pcm_probe: self.cfg.lab_pcm_probe.clone(),
            playback_state: self.transport.playback_state.clone(),
            current_source: self.transport.current_source.clone(),
            current_file: self.transport.current_file.clone(),
            position: self.transport.position,
            duration: self.transport.duration,
            sample_rate: self.topology.sample_rate,
            num_channels: self.topology.num_channels,
            playback_channels: self.topology.playback_channels,
            volume: self.control.volume,
            muted: self.control.muted,
            processing_bypassed: self.topology.processing_bypassed,
            underruns: self.telemetry.underruns,
            playback_output_device: self.output_health.playback_output_device.clone(),
            playback_callback_count: self.telemetry.playback_callback_count,
            playback_buffer_fill_percent: self.telemetry.playback_buffer_fill_percent,
            playback_stream_error_count: self.telemetry.playback_stream_error_count,
            playback_frames_received: self.telemetry.playback_frames_received,
            playback_frames_written: self.telemetry.playback_frames_written,
            playback_frames_dropped: self.telemetry.playback_frames_dropped,
            playback_effective_sample_rate: self.telemetry.playback_effective_sample_rate,
            output_peak_linear: self.telemetry.output_peak_linear,
            output_clipping_detected: self.telemetry.output_clipping_detected,
            playback_peak_max_linear: self.telemetry.playback_peak_max_linear,
            playback_epoch: self.transport.playback_epoch,
            playback_output_generation: self.output_health.playback_output_generation,
            playback_incident: self.output_health.playback_incident.clone(),
            flushes_sent: self.transport.flushes_sent,
            gen_ahead_events: self.transport.gen_ahead_events,
            decoder_attempt: self.transport.decoder_attempt,
            peak_record_complete: self.telemetry.peak_record_complete,
            worker_death_poisoned: self.health.worker_death_poisoned,
            plugin_latency_samples: self.topology.plugin_latency_samples,
            latency_compensation_enabled: self.cfg.latency_compensation_enabled,
            output_access_mode: self.cfg.output_access_mode,
            output_access_status: self.output_health.output_access_status,
            dsd_output_mode: self.cfg.dsd_output_mode,
            dsd_output_status: self.cfg.dsd_output_status,
            oversampling_policy: self.cfg.oversampling_policy,
            network_endpoint: self.cfg.network_endpoint.clone(),
            network_endpoint_status: self.cfg.network_endpoint_status,
            stream_metadata: self.transport.stream_metadata.clone(),
            last_error: self.health.last_error.clone(),
            plugin_build_diagnostics: self.topology.plugin_build_diagnostics.clone(),
            seeking: self.transport.seeking,
            seeking_since,
            isolated_external_plugin_worker_statuses: self
                .telemetry
                .isolated_external_plugin_worker_statuses
                .clone(),
            hardware_sample_rate_change: self.output_health.hardware_sample_rate_change,
        }
    }

    fn alloc_op_id(&mut self) -> u64 {
        let id = self.next_op_id;
        self.next_op_id = self.next_op_id.wrapping_add(1);
        id
    }

    fn reset_live_output_meter(&mut self) {
        self.telemetry.output_peak_linear = 0.0;
        self.telemetry.output_clipping_detected = false;
    }

    fn clear_seeking(&mut self) {
        self.transport.seeking = false;
        self.transport.seeking_started_at = None;
        self.transport.seeking_deadline = None;
    }

    fn set_seeking(&mut self, now: EngineTime) {
        self.transport.seeking = true;
        self.transport.seeking_started_at = Some(now);
        self.transport.seeking_deadline =
            Some(now.saturating_add(Duration::from_millis(SEEKING_DISPLAY_TIMEOUT_MS)));
    }

    fn fold_epoch_peak(&mut self, candidate: f32) {
        if candidate.is_finite() && candidate > self.telemetry.playback_peak_max_linear {
            self.telemetry.playback_peak_max_linear = candidate;
        }
    }

    fn record_decoder_error_internal(&mut self, err: String) {
        log::debug!("[Manager Kernel] Decoder error: {err}");
        self.transport.playback_state = PlaybackState::Stopped;
        self.reset_live_output_meter();
        if !self.health.worker_death_poisoned {
            self.health.last_error = Some(err);
        }
        self.state_dirty = true;
    }

    fn take_current_async_decoder_causes(&mut self, target_attempt: DecodeAttempt) -> Vec<String> {
        let drained = std::mem::take(&mut self.pending_async_decoder_errors);
        let mut selected = Vec::new();
        for error in drained {
            if error.attempt == target_attempt {
                selected.push(error.message);
            } else {
                log::warn!(
                    "[Manager Kernel] Dropping async decoder error for attempt {} (current {}): {}",
                    error.attempt,
                    target_attempt,
                    error.message
                );
            }
        }
        selected
    }

    fn flush_pending_async_decoder_errors(&mut self) {
        if self.pending_async_decoder_errors.is_empty() {
            return;
        }
        if self
            .in_flight
            .as_ref()
            .is_some_and(InFlightTransaction::holds_async_decoder_errors)
        {
            return;
        }
        let causes = self.take_current_async_decoder_causes(self.transport.decoder_attempt);
        if causes.is_empty() {
            return;
        }
        if self.health.worker_death_poisoned {
            for message in &causes {
                log::warn!(
                    "[Manager Kernel] Dropping async decoder error on poisoned transport: {message}"
                );
            }
            return;
        }
        for message in causes {
            self.record_decoder_error_internal(message);
        }
    }

    /// Pure state transition function.
    pub fn step(&mut self, input: ManagerInput, now: EngineTime) -> Vec<ManagerEffect> {
        let mut effects = Vec::new();

        match self.lifecycle {
            ManagerLifecycle::Terminated => return effects,
            ManagerLifecycle::ShuttingDown { .. } => {
                if matches!(input, ManagerInput::ShutdownComplete) {
                    self.lifecycle = ManagerLifecycle::Terminated;
                }
                return effects;
            }
            ManagerLifecycle::Running => {}
        }

        match input {
            ManagerInput::Command { id, command } => {
                if matches!(command, ManagerCommand::Shutdown) {
                    self.preempt_for_shutdown(Some(id), &mut effects);
                    return effects;
                }
                self.pending_commands.push_back((id, command));
            }
            ManagerInput::CommandChannelDisconnected => {
                self.preempt_for_shutdown(None, &mut effects);
                return effects;
            }
            ManagerInput::WatcherShutdownSignal => {
                if self.transport.playback_state != PlaybackState::Stopped {
                    self.transport.playback_state = PlaybackState::Stopped;
                    self.state_dirty = true;
                }
                self.preempt_for_shutdown(None, &mut effects);
                return effects;
            }
            ManagerInput::ShutdownComplete => {
                self.lifecycle = ManagerLifecycle::Terminated;
                return effects;
            }
            ManagerInput::ThreadEvent(event) => {
                self.apply_thread_event(event);
                self.state_dirty = true;
            }
            ManagerInput::ThreadEventBatch(events) => {
                if !events.is_empty() {
                    for event in events {
                        self.apply_thread_event(event);
                    }
                    self.state_dirty = true;
                }
            }
            ManagerInput::DecoderAsyncErrors(errors) => {
                if !errors.is_empty() {
                    self.pending_async_decoder_errors.extend(errors);
                    self.flush_pending_async_decoder_errors();
                }
            }
            ManagerInput::DispatchOutcome { op_id, result } => {
                self.handle_dispatch_outcome(op_id, result, now, &mut effects);
            }
            ManagerInput::HostCommitDispatched { op_id, result } => {
                self.handle_host_commit_dispatched(op_id, result, now, &mut effects);
            }
            ManagerInput::CancelOutcome { op_id, cancelled } => {
                self.handle_cancel_outcome(op_id, cancelled, now, &mut effects);
            }
            ManagerInput::ConfigFileLoaded { op_id, result } => {
                self.handle_config_file_loaded(op_id, result, now, &mut effects);
            }
            ManagerInput::WatcherConfigLoaded { priority, result } => match result {
                Ok(plugins) => match validate_plugin_configs(&plugins) {
                    Ok(()) => {
                        self.config_queue.enqueue(plugins, priority, now);
                    }
                    Err(e) => {
                        log::warn!("[Manager Kernel] Config validation failed: {e}");
                        self.config_queue.metrics.record_rejection();
                    }
                },
                Err(e) => {
                    log::warn!("[Manager Kernel] Config parse failed: {e}");
                }
            },
            ManagerInput::DecoderReply { op_id, response } => {
                self.handle_decoder_reply(op_id, response, now, &mut effects);
            }
            ManagerInput::DecoderReplyDisconnected => {
                self.health.decoder_finished = true;
                self.handle_decoder_disconnected(&mut effects);
            }
            ManagerInput::ProcessingReply { op_id, response } => {
                self.handle_processing_reply(op_id, response, now, &mut effects);
            }
            ManagerInput::ProcessingReplyDisconnected => {
                self.health.processing_finished = true;
                self.handle_processing_disconnected(&mut effects);
            }
            ManagerInput::PlaybackStopAck { stop_id, ack } => {
                self.handle_playback_stop_ack(stop_id, ack, &mut effects);
            }
            ManagerInput::PlaybackReconfigureReply { reconf_id, result } => {
                self.handle_playback_reconfigure_reply(reconf_id, result, now, &mut effects);
            }
            ManagerInput::HostBuildCompleted { build_id, result } => {
                self.handle_host_build_completed(build_id, result, now, &mut effects);
            }
            ManagerInput::WorkerHealthSnapshot {
                decoder_finished,
                processing_finished,
                processing_quarantined,
                playback_finished,
            } => {
                self.handle_worker_health_snapshot(
                    decoder_finished,
                    processing_finished,
                    processing_quarantined,
                    playback_finished,
                    &mut effects,
                );
            }
            ManagerInput::WorkerDied {
                worker,
                kind,
                retained_peak,
            } => {
                self.apply_worker_death(worker, kind, retained_peak);
            }
            ManagerInput::Tick => {}
        }

        // Advance time-driven housekeeping & transaction deadlines on every step.
        self.advance_timers(now, &mut effects);
        self.flush_pending_async_decoder_errors();
        self.try_start_next_work(now, &mut effects);
        self.flush_pending_async_decoder_errors();

        effects
    }

    fn preempt_for_shutdown(
        &mut self,
        shutdown_reply_id: Option<u64>,
        effects: &mut Vec<ManagerEffect>,
    ) {
        if let Some(tx) = self.in_flight.take() {
            match &tx {
                InFlightTransaction::OpeningDecoder { op_id, attempt, .. } => {
                    effects.push(ManagerEffect::AbandonDecoderOp { op_id: *op_id });
                    effects.push(ManagerEffect::CancelDecodeAttempt(*attempt));
                }
                InFlightTransaction::PausingDecoder { op_id, .. }
                | InFlightTransaction::ResumingDecoder { op_id, .. }
                | InFlightTransaction::SeekingDecoder { op_id, .. }
                | InFlightTransaction::AwaitingSimpleDecoderAck { op_id, .. }
                | InFlightTransaction::StoppingDecoder { op_id, .. } => {
                    effects.push(ManagerEffect::AbandonDecoderOp { op_id: *op_id });
                }
                InFlightTransaction::SyncingVolumeProcessing { op_id, .. }
                | InFlightTransaction::SyncingBypassProcessing { op_id, .. }
                | InFlightTransaction::SyncingParameterProcessing { op_id, .. }
                | InFlightTransaction::FetchingPluginData { op_id, .. } => {
                    effects.push(ManagerEffect::CancelAndAbandonProcessingOp { op_id: *op_id });
                }
                InFlightTransaction::CommittingHost {
                    op_id, generation, ..
                } => {
                    effects.push(ManagerEffect::TryCancelHostCommit {
                        op_id: *op_id,
                        generation: *generation,
                    });
                    effects.push(ManagerEffect::InvalidateHostUpdate {
                        generation: *generation,
                    });
                }
                InFlightTransaction::ReconfiguringPlayback { reconf_id, .. } => {
                    effects.push(ManagerEffect::TryCancelPlaybackReconfigure {
                        reconf_id: *reconf_id,
                    });
                }
                _ => {}
            }
            if let Some(prev_reply_id) = tx.reply_id() {
                effects.push(ManagerEffect::Reply {
                    id: prev_reply_id,
                    response: ManagerResponse::Error("Engine shutting down".to_string()),
                });
            }
        }
        while let Some((queued_id, _)) = self.pending_commands.pop_front() {
            effects.push(ManagerEffect::Reply {
                id: queued_id,
                response: ManagerResponse::Error("Engine shutting down".to_string()),
            });
        }
        self.config_queue.complete_processing();
        self.lifecycle = ManagerLifecycle::ShuttingDown {
            reply_id: shutdown_reply_id,
        };
        effects.push(ManagerEffect::ShutdownWorkers {
            reply_id: shutdown_reply_id,
        });
    }

    fn apply_worker_death(
        &mut self,
        worker: &'static str,
        kind: WorkerDeathKind,
        retained_peak: Option<f32>,
    ) {
        match worker {
            "decoder" => self.health.decoder_finished = true,
            "processing" => self.health.processing_finished = true,
            "playback" => self.health.playback_finished = true,
            _ => {}
        }
        self.transport.playback_state = PlaybackState::Stopped;
        self.clear_seeking();
        self.reset_live_output_meter();
        self.health.last_error = Some(format!("worker dead ({worker}): {}", kind.label()));
        self.health.worker_death_poisoned = true;
        self.telemetry.peak_record_complete = false;
        if let Some(peak) = retained_peak {
            self.fold_epoch_peak(peak);
        }
        self.state_dirty = true;
    }

    fn poison_for_processing_quarantine(
        &mut self,
        abandon_op_id: u64,
        invalidate_generation: Option<u64>,
        effects: &mut Vec<ManagerEffect>,
    ) {
        self.health.processing_quarantined = true;
        effects.push(ManagerEffect::QuarantineProcessing {
            abandon_op_id,
            invalidate_generation,
        });
        effects.push(ManagerEffect::SendPlaybackBestEffort(
            PlaybackCommand::Pause,
        ));
        effects.push(ManagerEffect::SendDecoderBestEffort(DecoderCommand::Pause));
        self.health.worker_death_poisoned = true;
        self.telemetry.peak_record_complete = false;
        self.transport.playback_state = PlaybackState::Stopped;
        self.clear_seeking();
        self.reset_live_output_meter();
        self.health.last_error = Some(
            "Processing worker quarantined after a stalled update; recreate the engine".into(),
        );
        self.state_dirty = true;
    }

    fn handle_worker_health_snapshot(
        &mut self,
        decoder_finished: bool,
        processing_finished: bool,
        processing_quarantined: bool,
        playback_finished: bool,
        effects: &mut Vec<ManagerEffect>,
    ) {
        self.health.decoder_finished |= decoder_finished;
        self.health.processing_finished |= processing_finished;
        self.health.playback_finished |= playback_finished;

        if processing_quarantined && !self.health.processing_quarantined {
            self.health.processing_quarantined = true;
            effects.push(ManagerEffect::SendPlaybackBestEffort(
                PlaybackCommand::Pause,
            ));
            effects.push(ManagerEffect::SendDecoderBestEffort(DecoderCommand::Pause));
            self.health.worker_death_poisoned = true;
            self.telemetry.peak_record_complete = false;
            self.transport.playback_state = PlaybackState::Stopped;
            self.clear_seeking();
            self.reset_live_output_meter();
            self.health.last_error = Some(
                "Processing worker quarantined after a stalled update; recreate the engine".into(),
            );
            self.state_dirty = true;
        }

        if self.health.playback_finished
            && let Some(InFlightTransaction::ReconfiguringPlayback {
                reconf_id: _,
                origin,
                reconciling: true,
                awaiting_cancel: false,
                ..
            }) = self.in_flight.take()
        {
            self.finish_playback_reconfigure_err(
                origin,
                "Playback reconfiguration worker stopped before replying".to_string(),
                effects,
            );
        }
    }

    fn advance_timers(&mut self, now: EngineTime, effects: &mut Vec<ManagerEffect>) {
        // 1. Expire display-only seeking indicator.
        if self.transport.seeking {
            let expired = self
                .transport
                .seeking_deadline
                .is_none_or(|deadline| now >= deadline);
            if expired {
                self.clear_seeking();
                self.state_dirty = true;
            }
        }

        // 2. Periodic isolated external plugin worker maintenance poll.
        if let Some(next_maint) = self.next_external_worker_maintenance
            && now >= next_maint
        {
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
            if !self.health.processing_quarantined && !self.health.processing_finished {
                effects.push(ManagerEffect::SendProcessingBestEffort(
                    ProcessingCommand::PollIsolatedExternalPluginWorkers,
                ));
            }
            self.next_external_worker_maintenance =
                Some(now.saturating_add(EXTERNAL_WORKER_MAINTENANCE_INTERVAL));
        }

        // 3. Active in-flight transaction deadline.
        let Some(deadline) = self
            .in_flight
            .as_ref()
            .and_then(InFlightTransaction::deadline)
        else {
            return;
        };
        if now < deadline {
            return;
        }

        let Some(tx) = self.in_flight.take() else {
            return;
        };
        match tx {
            InFlightTransaction::OpeningDecoder {
                reply_id,
                op_id,
                is_play_at,
                is_seek_reopen,
                attempt,
                ..
            } => {
                effects.push(ManagerEffect::AbandonDecoderOp { op_id });
                effects.push(ManagerEffect::CancelDecodeAttempt(attempt));
                let err = format!(
                    "Timed out waiting for decoder thread acknowledgment after {DECODER_COMMAND_TIMEOUT_MS}ms"
                );
                if is_play_at && !is_seek_reopen {
                    let causes =
                        self.take_current_async_decoder_causes(self.transport.decoder_attempt);
                    let chained =
                        crate::engine::manager_thread::thread_event_visitor::chain_decoder_causes(
                            err.clone(),
                            &causes,
                        );
                    self.record_decoder_error_internal(chained);
                }
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(err),
                });
            }
            InFlightTransaction::PausingDecoder {
                reply_id,
                op_id,
                rollback_epoch,
                ..
            } => {
                effects.push(ManagerEffect::AbandonDecoderOp { op_id });
                effects.push(ManagerEffect::SendPlaybackBestEffort(
                    PlaybackCommand::Resume {
                        epoch: rollback_epoch,
                    },
                ));
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(format!(
                        "Timed out waiting for decoder thread acknowledgment after {DECODER_COMMAND_TIMEOUT_MS}ms"
                    )),
                });
            }
            InFlightTransaction::ResumingDecoder {
                reply_id, op_id, ..
            }
            | InFlightTransaction::SeekingDecoder {
                reply_id, op_id, ..
            }
            | InFlightTransaction::AwaitingSimpleDecoderAck {
                reply_id, op_id, ..
            } => {
                effects.push(ManagerEffect::AbandonDecoderOp { op_id });
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(format!(
                        "Timed out waiting for decoder thread acknowledgment after {DECODER_COMMAND_TIMEOUT_MS}ms"
                    )),
                });
            }
            InFlightTransaction::StoppingDecoder {
                reply_id, op_id, ..
            } => {
                effects.push(ManagerEffect::AbandonDecoderOp { op_id });
                let err = format!(
                    "Timed out waiting for decoder thread acknowledgment after {DECODER_COMMAND_TIMEOUT_MS}ms"
                );
                log::warn!(
                    "[Manager Kernel] Decoder Stop failed ({err}); still quiescing playback"
                );
                self.begin_stop_playback(reply_id, Some(err), effects);
            }
            InFlightTransaction::StoppingPlayback {
                reply_id,
                stop_id,
                decoder_err,
                ..
            } => {
                if self.health.playback_finished {
                    if !self.health.worker_death_poisoned {
                        self.health.last_error =
                            Some("Playback worker exited before answering Stop".to_string());
                    }
                } else {
                    log::warn!(
                        "[Manager Kernel] Stop acknowledgment timed out after {PLAYBACK_STOP_ACK_TIMEOUT_MS}ms; collecting late"
                    );
                    if !self.health.worker_death_poisoned {
                        self.health.last_error = Some(format!(
                            "Timed out waiting for playback Stop acknowledgment after {PLAYBACK_STOP_ACK_TIMEOUT_MS}ms"
                        ));
                    }
                    self.pending_late_stop_ids.insert(stop_id);
                }
                self.converge_stopped_transport(false);
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: match decoder_err {
                        Some(e) => ManagerResponse::Error(e),
                        None => ManagerResponse::Ok,
                    },
                });
            }
            InFlightTransaction::SyncingVolumeProcessing {
                reply_id,
                op_id,
                volume,
                reconciling,
                deadline,
                reconciliation_deadline,
                ..
            } => {
                if !reconciling {
                    self.in_flight = Some(InFlightTransaction::SyncingVolumeProcessing {
                        reply_id,
                        op_id,
                        volume,
                        reconciling: false,
                        awaiting_cancel: true,
                        deadline,
                        reconciliation_deadline,
                    });
                    effects.push(ManagerEffect::TryCancelProcessingOp { op_id });
                } else if self.health.processing_finished {
                    effects.push(ManagerEffect::CancelAndAbandonProcessingOp { op_id });
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(
                            "Processing thread stopped while completing a claimed command"
                                .to_string(),
                        ),
                    });
                } else {
                    self.poison_for_processing_quarantine(op_id, None, effects);
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(
                            "Processing worker quarantined after a claimed command stalled".into(),
                        ),
                    });
                }
            }
            InFlightTransaction::SyncingBypassProcessing {
                reply_id,
                op_id,
                bypass,
                reconciling,
                deadline,
                reconciliation_deadline,
                ..
            } => {
                if !reconciling {
                    self.in_flight = Some(InFlightTransaction::SyncingBypassProcessing {
                        reply_id,
                        op_id,
                        bypass,
                        reconciling: false,
                        awaiting_cancel: true,
                        deadline,
                        reconciliation_deadline,
                    });
                    effects.push(ManagerEffect::TryCancelProcessingOp { op_id });
                } else if self.health.processing_finished {
                    effects.push(ManagerEffect::CancelAndAbandonProcessingOp { op_id });
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(
                            "Processing thread stopped while completing a claimed command"
                                .to_string(),
                        ),
                    });
                } else {
                    self.poison_for_processing_quarantine(op_id, None, effects);
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(
                            "Processing worker quarantined after a claimed command stalled".into(),
                        ),
                    });
                }
            }
            InFlightTransaction::SyncingParameterProcessing {
                reply_id,
                op_id,
                reconciling,
                deadline,
                reconciliation_deadline,
                ..
            } => {
                if !reconciling {
                    self.in_flight = Some(InFlightTransaction::SyncingParameterProcessing {
                        reply_id,
                        op_id,
                        reconciling: false,
                        awaiting_cancel: true,
                        deadline,
                        reconciliation_deadline,
                    });
                    effects.push(ManagerEffect::TryCancelProcessingOp { op_id });
                } else if self.health.processing_finished {
                    effects.push(ManagerEffect::CancelAndAbandonProcessingOp { op_id });
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(
                            "Processing thread stopped while completing a claimed parameter update"
                                .to_string(),
                        ),
                    });
                } else {
                    self.poison_for_processing_quarantine(op_id, None, effects);
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(
                            "Processing worker quarantined after a claimed parameter update stalled"
                                .into(),
                        ),
                    });
                }
            }
            InFlightTransaction::FetchingPluginData {
                reply_id, op_id, ..
            } => {
                effects.push(ManagerEffect::CancelAndAbandonProcessingOp { op_id });
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error("Timeout waiting for plugin data".to_string()),
                });
            }
            InFlightTransaction::BuildingHost { origin, spec, .. } => {
                let kind_label = match spec {
                    HostBuildSpec::Chain(_) => "host",
                    HostBuildSpec::Graph(_) => "graph",
                };
                let diagnostic = PluginBuildDiagnostic::host(format!(
                    "plugin {kind_label} build timed out after {HOST_BUILD_TIMEOUT:?}"
                ));
                self.topology.plugin_build_diagnostics = vec![diagnostic.clone()];
                self.state_dirty = true;
                self.finish_topology_update_err(
                    origin,
                    ConfigError::PluginBuild { diagnostic },
                    false,
                    effects,
                );
            }
            InFlightTransaction::CommittingHost {
                origin,
                op_id,
                generation,
                spec,
                retry_count,
                commit_started_at,
                timeout_ms,
                reconciling,
                deadline,
                reconciliation_deadline,
                ..
            } => {
                if !reconciling {
                    self.in_flight = Some(InFlightTransaction::CommittingHost {
                        origin,
                        op_id,
                        generation,
                        spec,
                        retry_count,
                        commit_started_at,
                        timeout_ms,
                        reconciling: false,
                        awaiting_cancel: true,
                        deadline,
                        reconciliation_deadline,
                    });
                    effects.push(ManagerEffect::TryCancelHostCommit { op_id, generation });
                } else if self.health.processing_finished {
                    effects.push(ManagerEffect::InvalidateHostUpdate { generation });
                    self.finish_topology_update_err(
                        origin,
                        ConfigError::ProcessingError {
                            reason: "Processing thread stopped after claiming a host update before it acknowledged the terminal state".to_string(),
                        },
                        true,
                        effects,
                    );
                } else {
                    self.poison_for_processing_quarantine(op_id, Some(generation), effects);
                    self.finish_topology_update_err(
                        origin,
                        ConfigError::ProcessingError {
                            reason:
                                "Processing worker quarantined after a claimed host update stalled"
                                    .to_string(),
                        },
                        true,
                        effects,
                    );
                }
            }
            InFlightTransaction::ReconfiguringPlayback {
                reconf_id,
                origin,
                deadline,
                ..
            } => {
                self.in_flight = Some(InFlightTransaction::ReconfiguringPlayback {
                    reconf_id,
                    origin,
                    reconciling: false,
                    awaiting_cancel: true,
                    deadline,
                });
                effects.push(ManagerEffect::TryCancelPlaybackReconfigure { reconf_id });
            }
            other => {
                self.in_flight = Some(other);
            }
        }
    }

    fn try_start_next_work(&mut self, now: EngineTime, effects: &mut Vec<ManagerEffect>) {
        while self.in_flight.is_none() && matches!(self.lifecycle, ManagerLifecycle::Running) {
            if let Some((reply_id, command)) = self.pending_commands.pop_front() {
                self.begin_command(reply_id, command, now, effects);
                continue;
            }
            if !self.health.processing_quarantined
                && !self.health.worker_death_poisoned
                && self.config_queue.can_process_next()
                && let Some(plugins) = self.config_queue.start_processing(now)
            {
                self.start_host_build(
                    TopologyUpdateOrigin::QueuedReload,
                    HostBuildSpec::Chain(plugins),
                    0,
                    now,
                    effects,
                );
                continue;
            }
            break;
        }
    }

    fn begin_command(
        &mut self,
        reply_id: u64,
        command: ManagerCommand,
        now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        if poison_refuses_command(self.health.worker_death_poisoned, &command) {
            effects.push(ManagerEffect::Reply {
                id: reply_id,
                response: ManagerResponse::Error(POISON_REFUSAL.to_string()),
            });
            return;
        }

        match command {
            ManagerCommand::GetState => {
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::State(self.project_engine_state()),
                });
            }
            ManagerCommand::GetPosition => {
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Position(self.transport.position),
                });
            }
            ManagerCommand::Mute(muted) => {
                self.control.muted = muted;
                self.state_dirty = true;
                effects.push(ManagerEffect::SendPlaybackBestEffort(
                    PlaybackCommand::Mute(muted),
                ));
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Ok,
                });
            }
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
            ManagerCommand::MaintainIsolatedExternalPluginWorkers => {
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::DispatchingFireAndForgetProcessing {
                    reply_id,
                    op_id,
                });
                effects.push(ManagerEffect::DispatchProcessing {
                    op_id,
                    command: ProcessingCommand::PollIsolatedExternalPluginWorkers,
                });
            }
            ManagerCommand::Play(source) => {
                let attempt = self.transport.decoder_attempt.wrapping_add(1);
                let op_id = self.alloc_op_id();
                let prepare_pause_flush = self.transport.playback_state == PlaybackState::Paused;
                self.in_flight = Some(InFlightTransaction::DispatchingPlay {
                    reply_id,
                    op_id,
                    source: source.clone(),
                    position: 0.0,
                    is_play_at: false,
                    is_seek_reopen: false,
                    attempt,
                });
                effects.push(ManagerEffect::DispatchDecoder {
                    op_id,
                    command: DecoderCommand::Play(source, attempt),
                    counted_flush: true,
                    prepare_pause_flush,
                });
            }
            ManagerCommand::PlayAt(source, position) => {
                let attempt = self.transport.decoder_attempt.wrapping_add(1);
                let op_id = self.alloc_op_id();
                let prepare_pause_flush = self.transport.playback_state == PlaybackState::Paused;
                self.in_flight = Some(InFlightTransaction::DispatchingPlay {
                    reply_id,
                    op_id,
                    source: source.clone(),
                    position,
                    is_play_at: true,
                    is_seek_reopen: false,
                    attempt,
                });
                effects.push(ManagerEffect::DispatchDecoder {
                    op_id,
                    command: DecoderCommand::PlayAt(source, position, attempt),
                    counted_flush: true,
                    prepare_pause_flush,
                });
            }
            ManagerCommand::Pause => {
                if self.transport.playback_state == PlaybackState::Paused
                    || (self.transport.playback_state == PlaybackState::Stopped
                        && !self.cfg.driver_mode)
                {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Ok,
                    });
                    return;
                }
                let op_id = self.alloc_op_id();
                self.in_flight =
                    Some(InFlightTransaction::DispatchingPausePlayback { reply_id, op_id });
                effects.push(ManagerEffect::DispatchPlayback {
                    op_id,
                    command: PlaybackCommand::Pause,
                });
            }
            ManagerCommand::Resume => {
                if self.transport.current_source.is_none() && !self.cfg.driver_mode {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(
                            "Cannot resume without a paused source".into(),
                        ),
                    });
                    return;
                }
                match self.transport.playback_state {
                    PlaybackState::Playing => {
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Ok,
                        });
                    }
                    PlaybackState::Stopped => {
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(
                                "Cannot resume without a paused source".into(),
                            ),
                        });
                    }
                    PlaybackState::Paused => {
                        let op_id = self.alloc_op_id();
                        self.in_flight =
                            Some(InFlightTransaction::DispatchingResumeDecoder { reply_id, op_id });
                        effects.push(ManagerEffect::DispatchDecoder {
                            op_id,
                            command: DecoderCommand::Resume,
                            counted_flush: false,
                            prepare_pause_flush: false,
                        });
                    }
                }
            }
            ManagerCommand::Seek(position) => {
                let op_id = self.alloc_op_id();
                let prepare_pause_flush = self.transport.playback_state == PlaybackState::Paused;
                self.in_flight = Some(InFlightTransaction::DispatchingSeek {
                    reply_id,
                    op_id,
                    position,
                    saw_seek_complete: false,
                });
                effects.push(ManagerEffect::DispatchDecoder {
                    op_id,
                    command: DecoderCommand::Seek(position),
                    counted_flush: true,
                    prepare_pause_flush,
                });
            }
            ManagerCommand::QueueNext(source) => {
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::DispatchingSimpleDecoder {
                    reply_id,
                    op_id,
                    queued_next_update: QueuedNextMutation::Set(Some(source.clone())),
                });
                effects.push(ManagerEffect::ValidateAndDispatchQueueNext { op_id, source });
            }
            ManagerCommand::CancelNext => {
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::DispatchingSimpleDecoder {
                    reply_id,
                    op_id,
                    queued_next_update: QueuedNextMutation::Set(None),
                });
                effects.push(ManagerEffect::DispatchDecoder {
                    op_id,
                    command: DecoderCommand::CancelNext,
                    counted_flush: false,
                    prepare_pause_flush: false,
                });
            }
            ManagerCommand::Stop => {
                let stop_attempt = self.transport.decoder_attempt.wrapping_add(1);
                self.transport.decoder_attempt = stop_attempt;
                self.state_dirty = true;
                effects.push(ManagerEffect::CancelDecodeAttempt(stop_attempt));

                let op_id = self.alloc_op_id();
                let prepare_pause_flush = self.transport.playback_state == PlaybackState::Paused;
                self.in_flight =
                    Some(InFlightTransaction::DispatchingStopDecoder { reply_id, op_id });
                effects.push(ManagerEffect::DispatchDecoder {
                    op_id,
                    command: DecoderCommand::Stop,
                    counted_flush: true,
                    prepare_pause_flush,
                });
            }
            ManagerCommand::SetVolume(volume) => {
                if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(
                            "playback volume must be finite and between 0 and 1".into(),
                        ),
                    });
                    return;
                }
                if self.health.processing_finished {
                    self.control.volume = volume;
                    self.state_dirty = true;
                    effects.push(ManagerEffect::SendPlaybackBestEffort(
                        PlaybackCommand::SetVolume(volume),
                    ));
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Ok,
                    });
                    return;
                }
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::DispatchingVolumeProcessing {
                    reply_id,
                    op_id,
                    volume,
                });
                effects.push(ManagerEffect::DispatchProcessing {
                    op_id,
                    command: ProcessingCommand::SetPlaybackVolume(volume),
                });
            }
            ManagerCommand::BypassProcessing(bypass) => {
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::DispatchingBypassProcessing {
                    reply_id,
                    op_id,
                    bypass,
                });
                effects.push(ManagerEffect::DispatchProcessing {
                    op_id,
                    command: ProcessingCommand::Bypass(bypass),
                });
            }
            ManagerCommand::SetPluginParameter {
                plugin_index,
                param_id,
                value,
            } => {
                let op_id = self.alloc_op_id();
                self.in_flight =
                    Some(InFlightTransaction::DispatchingParameterProcessing { reply_id, op_id });
                effects.push(ManagerEffect::DispatchProcessing {
                    op_id,
                    command: ProcessingCommand::SetParameter {
                        plugin_index,
                        param_id,
                        value,
                    },
                });
            }
            ManagerCommand::GetPluginData(plugin_index) => {
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::DispatchingPluginData {
                    reply_id,
                    op_id,
                    plugin_index,
                    lpeq_op: None,
                });
                effects.push(ManagerEffect::DispatchProcessing {
                    op_id,
                    command: ProcessingCommand::GetPluginData(plugin_index),
                });
            }
            ManagerCommand::LinearPhaseEqRequest {
                plugin_index,
                band_index,
                new_band,
            } => {
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::DispatchingPluginData {
                    reply_id,
                    op_id,
                    plugin_index,
                    lpeq_op: Some(LinearPhaseEqOp::Request {
                        band_index,
                        new_band,
                    }),
                });
                effects.push(ManagerEffect::DispatchProcessing {
                    op_id,
                    command: ProcessingCommand::GetPluginData(plugin_index),
                });
            }
            ManagerCommand::LinearPhaseEqCancel { plugin_index } => {
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::DispatchingPluginData {
                    reply_id,
                    op_id,
                    plugin_index,
                    lpeq_op: Some(LinearPhaseEqOp::Cancel),
                });
                effects.push(ManagerEffect::DispatchProcessing {
                    op_id,
                    command: ProcessingCommand::GetPluginData(plugin_index),
                });
            }
            ManagerCommand::LinearPhaseEqStatus { plugin_index } => {
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::DispatchingPluginData {
                    reply_id,
                    op_id,
                    plugin_index,
                    lpeq_op: Some(LinearPhaseEqOp::Status),
                });
                effects.push(ManagerEffect::DispatchProcessing {
                    op_id,
                    command: ProcessingCommand::GetPluginData(plugin_index),
                });
            }
            ManagerCommand::UpdatePluginChain(plugins) => {
                if let Err(e) = validate_plugin_configs(&plugins) {
                    self.config_queue.metrics.record_rejection();
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e.to_string()),
                    });
                    return;
                }
                self.start_host_build(
                    TopologyUpdateOrigin::DirectChain { reply_id },
                    HostBuildSpec::Chain(plugins),
                    0,
                    now,
                    effects,
                );
            }
            ManagerCommand::UpdatePluginGraph(graph) => {
                self.start_host_build(
                    TopologyUpdateOrigin::DirectGraph { reply_id },
                    HostBuildSpec::Graph(graph),
                    0,
                    now,
                    effects,
                );
            }
            ManagerCommand::ReloadConfig => {
                if !self.cfg.has_config_path {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error("No config path configured".to_string()),
                    });
                    return;
                }
                let op_id = self.alloc_op_id();
                self.in_flight = Some(InFlightTransaction::LoadingConfigFile { reply_id, op_id });
                effects.push(ManagerEffect::LoadConfigFile { op_id });
            }
            ManagerCommand::Shutdown => {
                self.preempt_for_shutdown(Some(reply_id), effects);
            }
        }
    }

    fn start_host_build(
        &mut self,
        origin: TopologyUpdateOrigin,
        spec: HostBuildSpec,
        retry_count: usize,
        now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let build_id = self.alloc_op_id();
        let deadline = now.saturating_add(HOST_BUILD_TIMEOUT);
        self.in_flight = Some(InFlightTransaction::BuildingHost {
            origin,
            build_id,
            spec: spec.clone(),
            retry_count,
            deadline,
        });
        effects.push(ManagerEffect::SpawnHostBuild {
            build_id,
            spec,
            sample_rate: self.cfg.input_sample_rate,
            input_channels: self.cfg.input_channels,
            oversampling_policy: self.cfg.oversampling_policy,
            max_block_frames: self.cfg.max_block_frames,
        });
    }

    fn begin_stop_playback(
        &mut self,
        reply_id: u64,
        decoder_err: Option<String>,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let stop_id = self.alloc_op_id();
        self.in_flight = Some(InFlightTransaction::DispatchingStopPlayback {
            reply_id,
            stop_id,
            decoder_err,
        });
        effects.push(ManagerEffect::DispatchPlaybackStop { stop_id });
    }

    fn converge_stopped_transport(&mut self, clear_error_if_unpoisoned: bool) {
        self.transport.playback_state = PlaybackState::Stopped;
        self.transport.current_file = None;
        self.transport.current_source = None;
        self.transport.queued_next = None;
        self.transport.position = 0.0;
        self.clear_seeking();
        self.reset_live_output_meter();
        if clear_error_if_unpoisoned && !self.health.worker_death_poisoned {
            self.health.last_error = None;
        }
        self.state_dirty = true;
    }

    fn handle_dispatch_outcome(
        &mut self,
        incoming_op_id: u64,
        result: Result<(), String>,
        now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        let dec_deadline = || now.saturating_add(Duration::from_millis(DECODER_COMMAND_TIMEOUT_MS));
        let proc_deadlines = || {
            let timeout = Duration::from_millis(PROCESSING_COMMAND_TIMEOUT_MS);
            let dl = now.saturating_add(timeout);
            let recon_dl = dl.saturating_add(timeout.min(Duration::from_secs(1)));
            (dl, recon_dl)
        };

        match tx {
            InFlightTransaction::DispatchingPlay {
                reply_id,
                op_id,
                source,
                position,
                is_play_at,
                is_seek_reopen,
                attempt,
            } if op_id == incoming_op_id => match result {
                Ok(()) => {
                    // SEND-OK: advance flushes_sent AND decoder_attempt immediately!
                    self.transport.flushes_sent = self.transport.flushes_sent.wrapping_add(1);
                    self.transport.decoder_attempt = attempt;
                    self.state_dirty = true;
                    self.in_flight = Some(InFlightTransaction::OpeningDecoder {
                        reply_id,
                        op_id,
                        source,
                        position,
                        is_play_at,
                        is_seek_reopen,
                        attempt,
                        deadline: dec_deadline(),
                    });
                }
                Err(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::DispatchingPlayResume {
                reply_id,
                op_id,
                source,
                position,
                is_play_at,
                is_seek_reopen,
                epoch,
            } if op_id == incoming_op_id => match result {
                Ok(()) => {
                    if self.health.worker_death_poisoned {
                        effects.push(ManagerEffect::SendPlaybackBestEffort(
                            PlaybackCommand::Pause,
                        ));
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(POISON_REFUSAL.to_string()),
                        });
                        return;
                    }
                    self.transport.current_file =
                        source.as_path().map(std::path::Path::to_path_buf);
                    self.transport.current_source = Some(source);
                    self.transport.queued_next = None;
                    self.transport.playback_state = PlaybackState::Playing;
                    self.transport.position = if is_play_at { position } else { 0.0 };
                    self.transport.playback_epoch = epoch;
                    if is_seek_reopen {
                        self.set_seeking(now);
                    } else {
                        self.telemetry.playback_peak_max_linear = 0.0;
                        self.telemetry.peak_record_complete = true;
                        self.clear_seeking();
                        self.health.last_error = None;
                    }
                    self.state_dirty = true;
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Ok,
                    });
                }
                Err(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::DispatchingPausePlayback { reply_id, op_id }
                if op_id == incoming_op_id =>
            {
                match result {
                    Ok(()) => {
                        let dec_op_id = self.alloc_op_id();
                        let rollback_epoch = self.transport.playback_epoch;
                        self.in_flight = Some(InFlightTransaction::DispatchingPauseDecoder {
                            reply_id,
                            op_id: dec_op_id,
                            rollback_epoch,
                        });
                        effects.push(ManagerEffect::DispatchDecoder {
                            op_id: dec_op_id,
                            command: DecoderCommand::Pause,
                            counted_flush: false,
                            prepare_pause_flush: false,
                        });
                    }
                    Err(e) => {
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(e),
                        });
                    }
                }
            }
            InFlightTransaction::DispatchingPauseDecoder {
                reply_id,
                op_id,
                rollback_epoch,
            } if op_id == incoming_op_id => match result {
                Ok(()) => {
                    self.in_flight = Some(InFlightTransaction::PausingDecoder {
                        reply_id,
                        op_id,
                        rollback_epoch,
                        deadline: dec_deadline(),
                    });
                }
                Err(e) => {
                    effects.push(ManagerEffect::SendPlaybackBestEffort(
                        PlaybackCommand::Resume {
                            epoch: rollback_epoch,
                        },
                    ));
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::DispatchingResumeDecoder { reply_id, op_id }
                if op_id == incoming_op_id =>
            {
                match result {
                    Ok(()) => {
                        self.in_flight = Some(InFlightTransaction::ResumingDecoder {
                            reply_id,
                            op_id,
                            deadline: dec_deadline(),
                        });
                    }
                    Err(e) => {
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(e),
                        });
                    }
                }
            }
            InFlightTransaction::DispatchingResumePlayback { reply_id, op_id }
                if op_id == incoming_op_id =>
            {
                match result {
                    Ok(()) => {
                        if self.health.worker_death_poisoned {
                            effects.push(ManagerEffect::SendPlaybackBestEffort(
                                PlaybackCommand::Pause,
                            ));
                            effects.push(ManagerEffect::Reply {
                                id: reply_id,
                                response: ManagerResponse::Error(POISON_REFUSAL.to_string()),
                            });
                            return;
                        }
                        self.transport.playback_state = PlaybackState::Playing;
                        self.state_dirty = true;
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Ok,
                        });
                    }
                    Err(e) => {
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(e),
                        });
                    }
                }
            }
            InFlightTransaction::DispatchingSeek {
                reply_id,
                op_id,
                position,
                saw_seek_complete,
            } if op_id == incoming_op_id => match result {
                Ok(()) => {
                    self.transport.flushes_sent = self.transport.flushes_sent.wrapping_add(1);
                    self.state_dirty = true;
                    self.in_flight = Some(InFlightTransaction::SeekingDecoder {
                        reply_id,
                        op_id,
                        position,
                        saw_seek_complete,
                        deadline: dec_deadline(),
                    });
                }
                Err(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::DispatchingSimpleDecoder {
                reply_id,
                op_id,
                queued_next_update,
            } if op_id == incoming_op_id => match result {
                Ok(()) => {
                    self.in_flight = Some(InFlightTransaction::AwaitingSimpleDecoderAck {
                        reply_id,
                        op_id,
                        queued_next_update,
                        deadline: dec_deadline(),
                    });
                }
                Err(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::DispatchingStopDecoder { reply_id, op_id }
                if op_id == incoming_op_id =>
            {
                match result {
                    Ok(()) => {
                        self.transport.flushes_sent = self.transport.flushes_sent.wrapping_add(1);
                        self.state_dirty = true;
                        self.in_flight = Some(InFlightTransaction::StoppingDecoder {
                            reply_id,
                            op_id,
                            deadline: dec_deadline(),
                        });
                    }
                    Err(e) => {
                        log::warn!(
                            "[Manager Kernel] Decoder Stop send failed ({e}); still quiescing playback"
                        );
                        self.begin_stop_playback(reply_id, Some(e), effects);
                    }
                }
            }
            InFlightTransaction::DispatchingStopPlayback {
                reply_id,
                stop_id,
                decoder_err,
            } if stop_id == incoming_op_id => {
                if result.is_ok() {
                    self.in_flight = Some(InFlightTransaction::StoppingPlayback {
                        reply_id,
                        stop_id,
                        decoder_err,
                        deadline: now
                            .saturating_add(Duration::from_millis(PLAYBACK_STOP_ACK_TIMEOUT_MS)),
                    });
                } else {
                    self.converge_stopped_transport(true);
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: match decoder_err {
                            Some(e) => ManagerResponse::Error(e),
                            None => ManagerResponse::Ok,
                        },
                    });
                }
            }
            InFlightTransaction::DispatchingFireAndForgetProcessing { reply_id, op_id }
                if op_id == incoming_op_id =>
            {
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: match result {
                        Ok(()) => ManagerResponse::Ok,
                        Err(e) => ManagerResponse::Error(e),
                    },
                });
            }
            InFlightTransaction::DispatchingVolumeProcessing {
                reply_id,
                op_id,
                volume,
            } if op_id == incoming_op_id => match result {
                Ok(()) => {
                    let (deadline, reconciliation_deadline) = proc_deadlines();
                    self.in_flight = Some(InFlightTransaction::SyncingVolumeProcessing {
                        reply_id,
                        op_id,
                        volume,
                        reconciling: false,
                        awaiting_cancel: false,
                        deadline,
                        reconciliation_deadline,
                    });
                }
                Err(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::DispatchingBypassProcessing {
                reply_id,
                op_id,
                bypass,
            } if op_id == incoming_op_id => match result {
                Ok(()) => {
                    let (deadline, reconciliation_deadline) = proc_deadlines();
                    self.in_flight = Some(InFlightTransaction::SyncingBypassProcessing {
                        reply_id,
                        op_id,
                        bypass,
                        reconciling: false,
                        awaiting_cancel: false,
                        deadline,
                        reconciliation_deadline,
                    });
                }
                Err(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::DispatchingParameterProcessing { reply_id, op_id }
                if op_id == incoming_op_id =>
            {
                match result {
                    Ok(()) => {
                        let (deadline, reconciliation_deadline) = proc_deadlines();
                        self.in_flight = Some(InFlightTransaction::SyncingParameterProcessing {
                            reply_id,
                            op_id,
                            reconciling: false,
                            awaiting_cancel: false,
                            deadline,
                            reconciliation_deadline,
                        });
                    }
                    Err(e) => {
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(e),
                        });
                    }
                }
            }
            InFlightTransaction::DispatchingPluginData {
                reply_id,
                op_id,
                plugin_index,
                lpeq_op,
            } if op_id == incoming_op_id => match result {
                Ok(()) => {
                    self.in_flight = Some(InFlightTransaction::FetchingPluginData {
                        reply_id,
                        op_id,
                        plugin_index,
                        lpeq_op,
                        deadline: now.saturating_add(PLUGIN_DATA_TIMEOUT),
                    });
                }
                Err(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::DispatchingPlaybackReconfigure { reconf_id, origin }
                if reconf_id == incoming_op_id =>
            {
                match result {
                    Ok(()) => {
                        self.in_flight = Some(InFlightTransaction::ReconfiguringPlayback {
                            reconf_id,
                            origin,
                            reconciling: false,
                            awaiting_cancel: false,
                            deadline: now.saturating_add(PLAYBACK_RECONFIGURE_TIMEOUT),
                        });
                    }
                    Err(e) => {
                        self.finish_playback_reconfigure_err(origin, e, effects);
                    }
                }
            }
            other => {
                self.in_flight = Some(other);
            }
        }
    }

    fn handle_host_commit_dispatched(
        &mut self,
        incoming_op_id: u64,
        result: Result<u64, String>,
        now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        let InFlightTransaction::DispatchingHostCommit {
            origin,
            op_id,
            spec,
            retry_count,
        } = tx
        else {
            self.in_flight = Some(tx);
            return;
        };
        if op_id != incoming_op_id {
            self.in_flight = Some(InFlightTransaction::DispatchingHostCommit {
                origin,
                op_id,
                spec,
                retry_count,
            });
            return;
        }
        match result {
            Ok(generation) => {
                let timeout = match &spec {
                    HostBuildSpec::Chain(plugins) => estimate_update_timeout(plugins),
                    HostBuildSpec::Graph(graph) => estimate_graph_update_timeout(graph),
                };
                let deadline = now.saturating_add(timeout);
                let reconciliation_deadline =
                    deadline.saturating_add(timeout.min(Duration::from_secs(1)));
                self.in_flight = Some(InFlightTransaction::CommittingHost {
                    origin,
                    op_id,
                    generation,
                    spec,
                    retry_count,
                    commit_started_at: now,
                    timeout_ms: timeout.as_millis() as u64,
                    reconciling: false,
                    awaiting_cancel: false,
                    deadline,
                    reconciliation_deadline,
                });
            }
            Err(_) => {
                self.finish_topology_update_err(
                    origin,
                    ConfigError::ChannelDisconnected,
                    false,
                    effects,
                );
            }
        }
    }

    fn handle_cancel_outcome(
        &mut self,
        incoming_op_id: u64,
        cancelled: bool,
        _now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        match tx {
            InFlightTransaction::SyncingVolumeProcessing {
                reply_id,
                op_id,
                volume,
                awaiting_cancel: true,
                reconciliation_deadline,
                ..
            } if op_id == incoming_op_id => {
                if cancelled {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(format!(
                            "Timed out waiting for processing thread acknowledgment after {PROCESSING_COMMAND_TIMEOUT_MS}ms"
                        )),
                    });
                } else {
                    self.in_flight = Some(InFlightTransaction::SyncingVolumeProcessing {
                        reply_id,
                        op_id,
                        volume,
                        reconciling: true,
                        awaiting_cancel: false,
                        deadline: reconciliation_deadline,
                        reconciliation_deadline,
                    });
                }
            }
            InFlightTransaction::SyncingBypassProcessing {
                reply_id,
                op_id,
                bypass,
                awaiting_cancel: true,
                reconciliation_deadline,
                ..
            } if op_id == incoming_op_id => {
                if cancelled {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(format!(
                            "Timed out waiting for processing thread acknowledgment after {PROCESSING_COMMAND_TIMEOUT_MS}ms"
                        )),
                    });
                } else {
                    self.in_flight = Some(InFlightTransaction::SyncingBypassProcessing {
                        reply_id,
                        op_id,
                        bypass,
                        reconciling: true,
                        awaiting_cancel: false,
                        deadline: reconciliation_deadline,
                        reconciliation_deadline,
                    });
                }
            }
            InFlightTransaction::SyncingParameterProcessing {
                reply_id,
                op_id,
                awaiting_cancel: true,
                reconciliation_deadline,
                ..
            } if op_id == incoming_op_id => {
                if cancelled {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(format!(
                            "Timed out waiting for parameter update after {PROCESSING_COMMAND_TIMEOUT_MS}ms"
                        )),
                    });
                } else {
                    self.in_flight = Some(InFlightTransaction::SyncingParameterProcessing {
                        reply_id,
                        op_id,
                        reconciling: true,
                        awaiting_cancel: false,
                        deadline: reconciliation_deadline,
                        reconciliation_deadline,
                    });
                }
            }
            InFlightTransaction::CommittingHost {
                origin,
                op_id,
                generation,
                spec,
                retry_count,
                commit_started_at,
                timeout_ms,
                awaiting_cancel: true,
                reconciliation_deadline,
                ..
            } if op_id == incoming_op_id => {
                if cancelled {
                    effects.push(ManagerEffect::InvalidateHostUpdate { generation });
                    self.finish_topology_update_err(
                        origin,
                        ConfigError::TimeoutError {
                            waited_ms: timeout_ms,
                        },
                        true,
                        effects,
                    );
                } else {
                    self.in_flight = Some(InFlightTransaction::CommittingHost {
                        origin,
                        op_id,
                        generation,
                        spec,
                        retry_count,
                        commit_started_at,
                        timeout_ms,
                        reconciling: true,
                        awaiting_cancel: false,
                        deadline: reconciliation_deadline,
                        reconciliation_deadline,
                    });
                }
            }
            InFlightTransaction::ReconfiguringPlayback {
                reconf_id,
                origin,
                awaiting_cancel: true,
                deadline,
                ..
            } if reconf_id == incoming_op_id => {
                if cancelled {
                    self.finish_playback_reconfigure_err(
                        origin,
                        format!(
                            "Playback reconfiguration timed out and was cancelled before installation after {}ms",
                            PLAYBACK_RECONFIGURE_TIMEOUT.as_millis()
                        ),
                        effects,
                    );
                } else if self.health.playback_finished {
                    self.finish_playback_reconfigure_err(
                        origin,
                        "Playback reconfiguration worker stopped before replying".to_string(),
                        effects,
                    );
                } else {
                    self.in_flight = Some(InFlightTransaction::ReconfiguringPlayback {
                        reconf_id,
                        origin,
                        reconciling: true,
                        awaiting_cancel: false,
                        deadline,
                    });
                }
            }
            other => {
                self.in_flight = Some(other);
            }
        }
    }

    fn handle_config_file_loaded(
        &mut self,
        incoming_op_id: u64,
        result: Result<Vec<PluginConfig>, String>,
        now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        let InFlightTransaction::LoadingConfigFile { reply_id, op_id } = tx else {
            self.in_flight = Some(tx);
            return;
        };
        if op_id != incoming_op_id {
            self.in_flight = Some(InFlightTransaction::LoadingConfigFile { reply_id, op_id });
            return;
        }
        let response = match result {
            Ok(plugins) => match validate_plugin_configs(&plugins) {
                Ok(()) => {
                    self.config_queue
                        .enqueue(plugins, ConfigUpdatePriority::UserDirect, now);
                    ManagerResponse::Ok
                }
                Err(e) => {
                    self.config_queue.metrics.record_rejection();
                    ManagerResponse::Error(format!("Config validation failed: {e}"))
                }
            },
            Err(e) => ManagerResponse::Error(format!("Config parse failed: {e}")),
        };
        effects.push(ManagerEffect::Reply {
            id: reply_id,
            response,
        });
    }

    fn handle_decoder_reply(
        &mut self,
        incoming_op_id: u64,
        response: DecoderResponse,
        _now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        match tx {
            InFlightTransaction::OpeningDecoder {
                reply_id,
                op_id,
                source,
                position,
                is_play_at,
                is_seek_reopen,
                attempt,
                ..
            } if op_id == incoming_op_id => match response {
                DecoderResponse::Ok => {
                    if self.health.worker_death_poisoned {
                        effects.push(ManagerEffect::CancelDecodeAttempt(attempt));
                        effects.push(ManagerEffect::SendDecoderBestEffort(DecoderCommand::Stop));
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(POISON_REFUSAL.to_string()),
                        });
                        return;
                    }
                    let epoch = self.transport.playback_epoch.wrapping_add(1);
                    let resume_op_id = self.alloc_op_id();
                    self.in_flight = Some(InFlightTransaction::DispatchingPlayResume {
                        reply_id,
                        op_id: resume_op_id,
                        source,
                        position,
                        is_play_at,
                        is_seek_reopen,
                        epoch,
                    });
                    effects.push(ManagerEffect::DispatchPlayback {
                        op_id: resume_op_id,
                        command: PlaybackCommand::Resume { epoch },
                    });
                }
                DecoderResponse::Error(e) => {
                    effects.push(ManagerEffect::CancelDecodeAttempt(attempt));
                    if is_play_at && !is_seek_reopen {
                        let causes =
                            self.take_current_async_decoder_causes(self.transport.decoder_attempt);
                        let chained = crate::engine::manager_thread::thread_event_visitor::chain_decoder_causes(
                            e.clone(),
                            &causes,
                        );
                        self.record_decoder_error_internal(chained);
                    }
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::PausingDecoder {
                reply_id,
                op_id,
                rollback_epoch,
                ..
            } if op_id == incoming_op_id => match response {
                DecoderResponse::Ok => {
                    self.transport.playback_state = PlaybackState::Paused;
                    self.state_dirty = true;
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Ok,
                    });
                }
                DecoderResponse::Error(e) => {
                    effects.push(ManagerEffect::SendPlaybackBestEffort(
                        PlaybackCommand::Resume {
                            epoch: rollback_epoch,
                        },
                    ));
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::ResumingDecoder {
                reply_id, op_id, ..
            } if op_id == incoming_op_id => match response {
                DecoderResponse::Ok => {
                    if self.health.worker_death_poisoned {
                        effects.push(ManagerEffect::SendDecoderBestEffort(DecoderCommand::Pause));
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(POISON_REFUSAL.to_string()),
                        });
                        return;
                    }
                    let resume_op_id = self.alloc_op_id();
                    let epoch = self.transport.playback_epoch;
                    self.in_flight = Some(InFlightTransaction::DispatchingResumePlayback {
                        reply_id,
                        op_id: resume_op_id,
                    });
                    effects.push(ManagerEffect::DispatchPlayback {
                        op_id: resume_op_id,
                        command: PlaybackCommand::Resume { epoch },
                    });
                }
                DecoderResponse::Error(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::SeekingDecoder {
                reply_id,
                op_id,
                position,
                saw_seek_complete,
                ..
            } if op_id == incoming_op_id => match response {
                DecoderResponse::Ok => {
                    if self.health.worker_death_poisoned {
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(POISON_REFUSAL.to_string()),
                        });
                        return;
                    }
                    self.transport.position = position;
                    if saw_seek_complete {
                        self.clear_seeking();
                    } else {
                        self.set_seeking(_now);
                    }
                    self.state_dirty = true;
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Ok,
                    });
                }
                DecoderResponse::Error(e) if e == "No decoder" => {
                    let live = self.transport.playback_state != PlaybackState::Stopped;
                    if let (true, Some(source)) = (live, self.transport.current_source.clone()) {
                        let reopen_attempt = self.transport.decoder_attempt.wrapping_add(1);
                        let play_op_id = self.alloc_op_id();
                        let prepare_pause_flush =
                            self.transport.playback_state == PlaybackState::Paused;
                        self.in_flight = Some(InFlightTransaction::DispatchingPlay {
                            reply_id,
                            op_id: play_op_id,
                            source: source.clone(),
                            position,
                            is_play_at: true,
                            is_seek_reopen: true,
                            attempt: reopen_attempt,
                        });
                        effects.push(ManagerEffect::DispatchDecoder {
                            op_id: play_op_id,
                            command: DecoderCommand::PlayAt(source, position, reopen_attempt),
                            counted_flush: true,
                            prepare_pause_flush,
                        });
                    } else {
                        let causes =
                            self.take_current_async_decoder_causes(self.transport.decoder_attempt);
                        if !causes.is_empty() {
                            let chained = crate::engine::manager_thread::thread_event_visitor::chain_decoder_causes(
                                e.clone(),
                                &causes,
                            );
                            self.record_decoder_error_internal(chained);
                        }
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Error(e),
                        });
                    }
                }
                DecoderResponse::Error(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::AwaitingSimpleDecoderAck {
                reply_id,
                op_id,
                queued_next_update,
                ..
            } if op_id == incoming_op_id => match response {
                DecoderResponse::Ok => {
                    let QueuedNextMutation::Set(next_src) = queued_next_update;
                    self.transport.queued_next = next_src;
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Ok,
                    });
                }
                DecoderResponse::Error(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
            },
            InFlightTransaction::StoppingDecoder {
                reply_id, op_id, ..
            } if op_id == incoming_op_id => {
                let decoder_err = match response {
                    DecoderResponse::Ok => None,
                    DecoderResponse::Error(e) => {
                        log::warn!(
                            "[Manager Kernel] Decoder Stop failed ({e}); still quiescing playback"
                        );
                        Some(e)
                    }
                };
                self.begin_stop_playback(reply_id, decoder_err, effects);
            }
            other => {
                self.in_flight = Some(other);
            }
        }
    }

    fn handle_decoder_disconnected(&mut self, effects: &mut Vec<ManagerEffect>) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        let err = "Decoder thread exited before acknowledging command".to_string();
        match tx {
            InFlightTransaction::OpeningDecoder {
                reply_id,
                op_id,
                is_play_at,
                is_seek_reopen,
                attempt,
                ..
            } => {
                effects.push(ManagerEffect::AbandonDecoderOp { op_id });
                effects.push(ManagerEffect::CancelDecodeAttempt(attempt));
                if is_play_at && !is_seek_reopen {
                    let causes =
                        self.take_current_async_decoder_causes(self.transport.decoder_attempt);
                    let chained =
                        crate::engine::manager_thread::thread_event_visitor::chain_decoder_causes(
                            err.clone(),
                            &causes,
                        );
                    self.record_decoder_error_internal(chained);
                }
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(err),
                });
            }
            InFlightTransaction::PausingDecoder {
                reply_id,
                op_id,
                rollback_epoch,
                ..
            } => {
                effects.push(ManagerEffect::AbandonDecoderOp { op_id });
                effects.push(ManagerEffect::SendPlaybackBestEffort(
                    PlaybackCommand::Resume {
                        epoch: rollback_epoch,
                    },
                ));
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(err),
                });
            }
            InFlightTransaction::ResumingDecoder {
                reply_id, op_id, ..
            }
            | InFlightTransaction::SeekingDecoder {
                reply_id, op_id, ..
            }
            | InFlightTransaction::AwaitingSimpleDecoderAck {
                reply_id, op_id, ..
            } => {
                effects.push(ManagerEffect::AbandonDecoderOp { op_id });
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(err),
                });
            }
            InFlightTransaction::StoppingDecoder {
                reply_id, op_id, ..
            } => {
                effects.push(ManagerEffect::AbandonDecoderOp { op_id });
                self.begin_stop_playback(reply_id, Some(err), effects);
            }
            other => {
                self.in_flight = Some(other);
            }
        }
    }

    fn handle_processing_reply(
        &mut self,
        incoming_op_id: u64,
        response: ProcessingResponse,
        now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        match tx {
            InFlightTransaction::SyncingVolumeProcessing {
                reply_id,
                op_id,
                volume,
                reconciling,
                awaiting_cancel,
                deadline,
                reconciliation_deadline,
            } if op_id == incoming_op_id => match response {
                ProcessingResponse::Ok => {
                    self.control.volume = volume;
                    self.state_dirty = true;
                    effects.push(ManagerEffect::SendPlaybackBestEffort(
                        PlaybackCommand::SetVolume(volume),
                    ));
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Ok,
                    });
                }
                ProcessingResponse::Error(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
                _ => {
                    self.in_flight = Some(InFlightTransaction::SyncingVolumeProcessing {
                        reply_id,
                        op_id,
                        volume,
                        reconciling,
                        awaiting_cancel,
                        deadline,
                        reconciliation_deadline,
                    });
                }
            },
            InFlightTransaction::SyncingBypassProcessing {
                reply_id,
                op_id,
                bypass,
                reconciling,
                awaiting_cancel,
                deadline,
                reconciliation_deadline,
            } if op_id == incoming_op_id => match response {
                ProcessingResponse::Ok => {
                    let prev_rate = self
                        .topology
                        .effective_output_rate(self.cfg.input_sample_rate);
                    self.topology.processing_bypassed = bypass;
                    self.state_dirty = true;
                    let target_rate = self
                        .topology
                        .effective_output_rate(self.cfg.input_sample_rate);
                    let target_channels = self
                        .topology
                        .effective_playback_channels(self.cfg.max_output_channels);

                    if target_rate > 0
                        && target_channels > 0
                        && (target_rate != prev_rate
                            || target_channels != self.topology.playback_channels)
                    {
                        let reconf_id = self.alloc_op_id();
                        self.in_flight =
                            Some(InFlightTransaction::DispatchingPlaybackReconfigure {
                                reconf_id,
                                origin: ReconfigureOrigin::Bypass {
                                    reply_id,
                                    bypassed: bypass,
                                },
                            });
                        effects.push(ManagerEffect::DispatchPlaybackReconfigure {
                            reconf_id,
                            sample_rate: target_rate,
                            channels: target_channels,
                        });
                    } else {
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Ok,
                        });
                    }
                }
                ProcessingResponse::Error(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
                _ => {
                    self.in_flight = Some(InFlightTransaction::SyncingBypassProcessing {
                        reply_id,
                        op_id,
                        bypass,
                        reconciling,
                        awaiting_cancel,
                        deadline,
                        reconciliation_deadline,
                    });
                }
            },
            InFlightTransaction::SyncingParameterProcessing {
                reply_id,
                op_id,
                reconciling,
                awaiting_cancel,
                deadline,
                reconciliation_deadline,
            } if op_id == incoming_op_id => match response {
                ProcessingResponse::ParameterUpdated {
                    output_channels,
                    output_sample_rate,
                    latency_samples,
                } => {
                    let prev_rate = self
                        .topology
                        .effective_output_rate(self.cfg.input_sample_rate);
                    let bypassed = self.topology.processing_bypassed;
                    self.topology.plugin_latency_samples = latency_samples;
                    self.topology.num_channels = output_channels;
                    self.topology.sample_rate = output_sample_rate;
                    self.state_dirty = true;

                    let target_rate = effective_output_rate_for(
                        self.cfg.input_sample_rate,
                        output_sample_rate,
                        bypassed,
                    );
                    let target_channels = effective_playback_channels_for(
                        output_channels,
                        self.cfg.max_output_channels,
                    );
                    if target_rate > 0
                        && target_channels > 0
                        && (target_rate != prev_rate
                            || target_channels != self.topology.playback_channels)
                    {
                        let reconf_id = self.alloc_op_id();
                        self.in_flight =
                            Some(InFlightTransaction::DispatchingPlaybackReconfigure {
                                reconf_id,
                                origin: ReconfigureOrigin::SetParameter { reply_id },
                            });
                        effects.push(ManagerEffect::DispatchPlaybackReconfigure {
                            reconf_id,
                            sample_rate: target_rate,
                            channels: target_channels,
                        });
                    } else {
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Ok,
                        });
                    }
                }
                ProcessingResponse::Error(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
                _ => {
                    self.in_flight = Some(InFlightTransaction::SyncingParameterProcessing {
                        reply_id,
                        op_id,
                        reconciling,
                        awaiting_cancel,
                        deadline,
                        reconciliation_deadline,
                    });
                }
            },
            InFlightTransaction::FetchingPluginData {
                reply_id,
                op_id,
                plugin_index,
                lpeq_op,
                deadline,
            } if op_id == incoming_op_id => match response {
                ProcessingResponse::PluginData(data) => {
                    let manager_resp = match lpeq_op {
                        None => ManagerResponse::PluginData(data),
                        Some(op) => execute_linear_phase_eq_op(plugin_index, op, data),
                    };
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: manager_resp,
                    });
                }
                ProcessingResponse::Error(e) => {
                    effects.push(ManagerEffect::Reply {
                        id: reply_id,
                        response: ManagerResponse::Error(e),
                    });
                }
                _ => {
                    self.in_flight = Some(InFlightTransaction::FetchingPluginData {
                        reply_id,
                        op_id,
                        plugin_index,
                        lpeq_op,
                        deadline,
                    });
                }
            },
            InFlightTransaction::CommittingHost {
                origin,
                op_id,
                generation,
                spec,
                retry_count,
                commit_started_at,
                timeout_ms,
                reconciling,
                awaiting_cancel,
                deadline,
                reconciliation_deadline,
            } if op_id == incoming_op_id => match response {
                ProcessingResponse::PluginChainUpdated {
                    generation: resp_gen,
                    output_channels,
                    output_sample_rate,
                    latency_samples,
                    ..
                } if resp_gen == generation => {
                    self.topology.host_generation = generation;
                    let old_effective_rate = self
                        .topology
                        .effective_output_rate(self.cfg.input_sample_rate);
                    let target_channels = effective_playback_channels_for(
                        output_channels,
                        self.cfg.max_output_channels,
                    );
                    let target_rate = effective_output_rate_for(
                        self.cfg.input_sample_rate,
                        output_sample_rate,
                        self.topology.processing_bypassed,
                    );

                    if target_rate > 0
                        && target_channels > 0
                        && (target_channels != self.topology.playback_channels
                            || target_rate != old_effective_rate)
                    {
                        let reconf_id = self.alloc_op_id();
                        self.in_flight =
                            Some(InFlightTransaction::DispatchingPlaybackReconfigure {
                                reconf_id,
                                origin: ReconfigureOrigin::Topology {
                                    origin,
                                    output_channels,
                                    output_sample_rate,
                                    latency_samples,
                                    commit_started_at,
                                },
                            });
                        effects.push(ManagerEffect::DispatchPlaybackReconfigure {
                            reconf_id,
                            sample_rate: target_rate,
                            channels: target_channels,
                        });
                    } else {
                        self.topology.num_channels = output_channels;
                        self.topology.sample_rate = output_sample_rate;
                        self.topology.plugin_latency_samples = latency_samples;
                        self.state_dirty = true;
                        self.finish_topology_update_ok(origin, commit_started_at, now, effects);
                    }
                }
                ProcessingResponse::Error(reason) => {
                    let is_stale =
                        reason == "stale prepared host update: active host changed before commit";
                    if is_stale
                        && matches!(spec, HostBuildSpec::Chain(_))
                        && retry_count < MAX_STALE_HOST_UPDATE_RETRIES
                    {
                        if origin.records_chain_metrics() {
                            self.config_queue.metrics.record_failure();
                        }
                        log::debug!(
                            "[Manager Kernel] Prepared host became stale; retrying build (attempt {})",
                            retry_count + 1
                        );
                        self.start_host_build(origin, spec, retry_count + 1, now, effects);
                    } else {
                        self.finish_topology_update_err(
                            origin,
                            ConfigError::ProcessingError { reason },
                            true,
                            effects,
                        );
                    }
                }
                _ => {
                    self.in_flight = Some(InFlightTransaction::CommittingHost {
                        origin,
                        op_id,
                        generation,
                        spec,
                        retry_count,
                        commit_started_at,
                        timeout_ms,
                        reconciling,
                        awaiting_cancel,
                        deadline,
                        reconciliation_deadline,
                    });
                }
            },
            other => {
                self.in_flight = Some(other);
            }
        }
    }

    fn handle_processing_disconnected(&mut self, effects: &mut Vec<ManagerEffect>) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        match tx {
            InFlightTransaction::SyncingVolumeProcessing {
                reply_id, op_id, ..
            }
            | InFlightTransaction::SyncingBypassProcessing {
                reply_id, op_id, ..
            } => {
                effects.push(ManagerEffect::CancelAndAbandonProcessingOp { op_id });
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(
                        "Processing thread stopped while completing a claimed command".to_string(),
                    ),
                });
            }
            InFlightTransaction::SyncingParameterProcessing {
                reply_id, op_id, ..
            } => {
                effects.push(ManagerEffect::CancelAndAbandonProcessingOp { op_id });
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(
                        "Processing thread stopped while completing a claimed parameter update"
                            .to_string(),
                    ),
                });
            }
            InFlightTransaction::FetchingPluginData {
                reply_id, op_id, ..
            } => {
                effects.push(ManagerEffect::CancelAndAbandonProcessingOp { op_id });
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(
                        "Processing thread exited while waiting for plugin data".to_string(),
                    ),
                });
            }
            InFlightTransaction::CommittingHost {
                origin, generation, ..
            } => {
                effects.push(ManagerEffect::InvalidateHostUpdate { generation });
                self.finish_topology_update_err(
                    origin,
                    ConfigError::ProcessingError {
                        reason: "Processing thread stopped after claiming a host update before it acknowledged the terminal state".to_string(),
                    },
                    true,
                    effects,
                );
            }
            other => {
                self.in_flight = Some(other);
            }
        }
    }

    fn handle_playback_stop_ack(
        &mut self,
        incoming_stop_id: u64,
        ack: PlaybackStopAck,
        effects: &mut Vec<ManagerEffect>,
    ) {
        if let Some(InFlightTransaction::StoppingPlayback {
            reply_id,
            stop_id,
            decoder_err,
            deadline,
        }) = self.in_flight.take()
        {
            if stop_id == incoming_stop_id {
                if ack.epoch == self.transport.playback_epoch {
                    self.fold_epoch_peak(ack.epoch_peak_max);
                }
                self.converge_stopped_transport(true);
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: match decoder_err {
                        Some(e) => ManagerResponse::Error(e),
                        None => ManagerResponse::Ok,
                    },
                });
                return;
            }
            self.in_flight = Some(InFlightTransaction::StoppingPlayback {
                reply_id,
                stop_id,
                decoder_err,
                deadline,
            });
        }

        // Check if this is a late acknowledgment from an earlier timed-out Stop.
        if self.pending_late_stop_ids.remove(&incoming_stop_id)
            && ack.epoch == self.transport.playback_epoch
        {
            self.fold_epoch_peak(ack.epoch_peak_max);
            self.state_dirty = true;
        }
    }

    fn handle_playback_reconfigure_reply(
        &mut self,
        incoming_reconf_id: u64,
        result: Result<PlaybackConfiguration, String>,
        now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        let InFlightTransaction::ReconfiguringPlayback {
            reconf_id,
            origin,
            reconciling,
            awaiting_cancel,
            deadline,
        } = tx
        else {
            self.in_flight = Some(tx);
            return;
        };
        if reconf_id != incoming_reconf_id {
            self.in_flight = Some(InFlightTransaction::ReconfiguringPlayback {
                reconf_id,
                origin,
                reconciling,
                awaiting_cancel,
                deadline,
            });
            return;
        }

        match result {
            Ok(actual) => {
                self.adopt_output_generation(actual.output_generation);
                match origin {
                    ReconfigureOrigin::Bypass { reply_id, bypassed } => {
                        self.topology.playback_channels = actual.channels;
                        if !bypassed {
                            self.topology.sample_rate = actual.sample_rate;
                        }
                        self.state_dirty = true;
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Ok,
                        });
                    }
                    ReconfigureOrigin::SetParameter { reply_id } => {
                        self.topology.playback_channels = actual.channels;
                        if !self.topology.processing_bypassed {
                            self.topology.sample_rate = actual.sample_rate;
                        }
                        self.state_dirty = true;
                        effects.push(ManagerEffect::Reply {
                            id: reply_id,
                            response: ManagerResponse::Ok,
                        });
                    }
                    ReconfigureOrigin::Topology {
                        origin,
                        output_channels,
                        output_sample_rate,
                        latency_samples,
                        commit_started_at,
                    } => {
                        self.topology.num_channels = output_channels;
                        self.topology.playback_channels = actual.channels;
                        self.topology.sample_rate = if self.topology.processing_bypassed {
                            output_sample_rate
                        } else {
                            actual.sample_rate
                        };
                        self.topology.plugin_latency_samples = latency_samples;
                        self.state_dirty = true;
                        self.finish_topology_update_ok(origin, commit_started_at, now, effects);
                    }
                }
            }
            Err(error) => {
                self.finish_playback_reconfigure_err(origin, error, effects);
            }
        }
    }

    fn finish_playback_reconfigure_err(
        &mut self,
        origin: ReconfigureOrigin,
        error: String,
        effects: &mut Vec<ManagerEffect>,
    ) {
        match origin {
            ReconfigureOrigin::Bypass { reply_id, .. } => {
                log::warn!(
                    "[Manager Kernel] Playback reconfigure after bypass toggle failed: {error}"
                );
                self.transport.playback_state = PlaybackState::Stopped;
                self.clear_seeking();
                self.reset_live_output_meter();
                if !self.health.worker_death_poisoned {
                    self.health.last_error = Some(error);
                }
                self.state_dirty = true;
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Ok,
                });
            }
            ReconfigureOrigin::SetParameter { reply_id } => {
                let reason = format!(
                    "Parameter update committed, but playback output reconfiguration failed: {error}"
                );
                self.transport.playback_state = PlaybackState::Stopped;
                self.clear_seeking();
                self.reset_live_output_meter();
                if !self.health.worker_death_poisoned {
                    self.health.last_error = Some(reason.clone());
                }
                self.state_dirty = true;
                effects.push(ManagerEffect::Reply {
                    id: reply_id,
                    response: ManagerResponse::Error(reason),
                });
            }
            ReconfigureOrigin::Topology {
                origin,
                output_channels,
                output_sample_rate,
                latency_samples,
                ..
            } => {
                let prefix = match origin {
                    TopologyUpdateOrigin::DirectGraph { .. } => {
                        "Plugin graph committed, but playback output reconfiguration failed"
                    }
                    TopologyUpdateOrigin::DirectChain { .. }
                    | TopologyUpdateOrigin::QueuedReload => {
                        "Plugin host committed, but playback output reconfiguration failed"
                    }
                };
                let reason = format!("{prefix}: {error}");
                self.topology.num_channels = output_channels;
                self.topology.sample_rate = output_sample_rate;
                self.topology.plugin_latency_samples = latency_samples;
                self.transport.playback_state = PlaybackState::Stopped;
                if !self.health.worker_death_poisoned {
                    self.health.last_error = Some(reason.clone());
                }
                self.state_dirty = true;
                self.finish_topology_update_err(
                    origin,
                    ConfigError::ProcessingError { reason },
                    true,
                    effects,
                );
            }
        }
    }

    fn handle_host_build_completed(
        &mut self,
        incoming_build_id: u64,
        result: Result<(BuiltHostArtifact, Vec<PluginBuildDiagnostic>), PluginBuildDiagnostic>,
        _now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        let Some(tx) = self.in_flight.take() else {
            return;
        };
        let InFlightTransaction::BuildingHost {
            origin,
            build_id,
            spec,
            retry_count,
            deadline,
        } = tx
        else {
            self.in_flight = Some(tx);
            return;
        };
        if build_id != incoming_build_id {
            self.in_flight = Some(InFlightTransaction::BuildingHost {
                origin,
                build_id,
                spec,
                retry_count,
                deadline,
            });
            return;
        }

        let (artifact, build_diagnostics) = match result {
            Ok(pair) => pair,
            Err(diagnostic) => {
                log::error!("[Manager Kernel] Host build failed: {diagnostic}");
                self.topology.plugin_build_diagnostics = vec![diagnostic.clone()];
                self.state_dirty = true;
                self.finish_topology_update_err(
                    origin,
                    ConfigError::PluginBuild { diagnostic },
                    false,
                    effects,
                );
                return;
            }
        };

        for diagnostic in &build_diagnostics {
            log::warn!("[Manager Kernel] {diagnostic}");
        }
        let failed_required = build_diagnostics
            .iter()
            .find(|d| {
                matches!(
                    &d.target,
                    PluginBuildTarget::ChainPlugin { .. } | PluginBuildTarget::GraphNode { .. }
                )
            })
            .cloned();
        self.topology.plugin_build_diagnostics = build_diagnostics;
        self.state_dirty = true;

        if let Some(diagnostic) = failed_required {
            self.finish_topology_update_err(
                origin,
                ConfigError::PluginBuild { diagnostic },
                false,
                effects,
            );
            return;
        }

        let op_id = self.alloc_op_id();
        match artifact {
            BuiltHostArtifact::Real(host) => match PreparedHostUpdate::prepare(
                *host,
                self.cfg.input_sample_rate,
                self.topology.num_channels,
                self.topology.plugin_latency_samples,
            ) {
                Ok(prepared) => {
                    self.in_flight = Some(InFlightTransaction::DispatchingHostCommit {
                        origin,
                        op_id,
                        spec,
                        retry_count,
                    });
                    effects.push(ManagerEffect::DispatchHostCommit {
                        op_id,
                        update: Box::new(prepared),
                    });
                }
                Err(message) => {
                    self.finish_topology_update_err(
                        origin,
                        ConfigError::PluginBuild {
                            diagnostic: PluginBuildDiagnostic::host(message),
                        },
                        false,
                        effects,
                    );
                }
            },
            BuiltHostArtifact::Simulated {
                output_channels,
                output_sample_rate,
                latency_samples,
            } => {
                if output_channels == 0
                    || output_sample_rate == 0
                    || self.cfg.input_sample_rate == 0
                {
                    self.finish_topology_update_err(
                        origin,
                        ConfigError::PluginBuild {
                            diagnostic: PluginBuildDiagnostic::host(
                                "simulated plugin host geometry must be non-zero",
                            ),
                        },
                        false,
                        effects,
                    );
                    return;
                }
                self.in_flight = Some(InFlightTransaction::DispatchingHostCommit {
                    origin,
                    op_id,
                    spec,
                    retry_count,
                });
                effects.push(ManagerEffect::DispatchSimulatedHostCommit {
                    op_id,
                    expected_output_channels: self.topology.num_channels,
                    expected_latency_samples: self.topology.plugin_latency_samples,
                    output_channels,
                    output_sample_rate,
                    latency_samples,
                });
            }
        }
    }

    fn finish_topology_update_ok(
        &mut self,
        origin: TopologyUpdateOrigin,
        commit_started_at: EngineTime,
        now: EngineTime,
        effects: &mut Vec<ManagerEffect>,
    ) {
        if origin.records_chain_metrics() {
            self.config_queue
                .metrics
                .record_success(now.saturating_duration_since(commit_started_at));
        }
        if origin.is_queued_reload() {
            self.config_queue.complete_processing();
        } else {
            self.config_queue.clear_pending();
        }
        if let Some(reply_id) = origin.reply_id() {
            effects.push(ManagerEffect::Reply {
                id: reply_id,
                response: ManagerResponse::Ok,
            });
        }
    }

    fn finish_topology_update_err(
        &mut self,
        origin: TopologyUpdateOrigin,
        err: ConfigError,
        record_failure_metric: bool,
        effects: &mut Vec<ManagerEffect>,
    ) {
        if record_failure_metric && origin.records_chain_metrics() {
            self.config_queue.metrics.record_failure();
        }
        if origin.is_queued_reload() {
            log::error!("[Manager Kernel] Failed to apply queued config update: {err}");
            if !err.is_plugin_build_error() {
                let error_string = err.to_string();
                if self.health.last_error.as_deref() != Some(error_string.as_str())
                    && !self.health.worker_death_poisoned
                {
                    self.health.last_error = Some(error_string);
                    self.state_dirty = true;
                }
            }
            self.config_queue.complete_processing();
        } else if let Some(reply_id) = origin.reply_id() {
            effects.push(ManagerEffect::Reply {
                id: reply_id,
                response: ManagerResponse::Error(err.to_string()),
            });
        }
    }

    /// Adopt a hardware output stream generation, resetting per-stream counters on advance.
    pub fn adopt_output_generation(&mut self, generation: u64) -> bool {
        if generation == 0 || generation < self.output_health.playback_output_generation {
            return false;
        }
        if generation != self.output_health.playback_output_generation {
            self.telemetry.playback_callback_count = 0;
            self.telemetry.playback_buffer_fill_percent = 0;
            self.telemetry.playback_stream_error_count = 0;
            self.telemetry.playback_effective_sample_rate = 0;
            self.output_health.playback_output_generation = generation;
        }
        true
    }

    fn adopt_output_incident(
        &mut self,
        incident: Option<crate::PlaybackIncident>,
        generation: u64,
    ) {
        let Some(incident) = incident else { return };
        if incident.id == 0
            || incident.stream_generation == 0
            || incident.stream_generation > generation
        {
            return;
        }
        if let Some(resolution) = incident.resolution
            && (resolution.output_generation > generation
                || resolution.output_generation < incident.stream_generation
                || resolution.callback_count == 0)
        {
            return;
        }
        if let Some(current) = self.output_health.playback_incident.as_ref() {
            if current.id > incident.id {
                return;
            }
            if current.id == incident.id
                && (current.stream_generation != incident.stream_generation
                    || (current.resolution.is_some() && incident.resolution.is_none()))
            {
                return;
            }
        }
        if let Some(resolution) = incident.resolution
            && resolution.output_generation == generation
        {
            self.telemetry.playback_callback_count = self
                .telemetry
                .playback_callback_count
                .max(resolution.callback_count);
        }
        self.output_health.playback_incident = Some(incident);
    }

    fn apply_thread_event(&mut self, event: ThreadEvent) {
        match event {
            ThreadEvent::DecoderTagged { attempt, event } => {
                if attempt == self.transport.decoder_attempt {
                    self.apply_thread_event(*event);
                }
            }
            ThreadEvent::DecoderEndOfStream => {
                log::debug!("[Manager Kernel] Decoder end of stream (waiting for playback drain)");
            }
            ThreadEvent::DecoderGaplessTransition(source) => {
                log::info!(
                    "[Manager Kernel] Gapless transition to: {}",
                    source.display_name()
                );
                self.transport.current_file = source.as_path().map(std::path::Path::to_path_buf);
                self.transport.current_source = Some(source);
                self.transport.queued_next = None;
                self.transport.position = 0.0;
            }
            ThreadEvent::DecoderError(err) => {
                self.record_decoder_error_internal(err);
            }
            ThreadEvent::StreamMetadataChanged(metadata) => {
                self.transport.stream_metadata = metadata;
            }
            ThreadEvent::PlaybackOutputChanged {
                incident,
                generation,
                channels,
                device,
                access,
            } => {
                if self.adopt_output_generation(generation) {
                    self.adopt_output_incident(incident, generation);
                    self.topology.playback_channels = channels;
                    self.output_health.playback_output_device = device;
                    self.output_health.output_access_status = access;
                }
            }
            ThreadEvent::HardwareSampleRateChanged(new_rate) => {
                if new_rate > 0 && new_rate != self.topology.sample_rate {
                    log::info!(
                        "[Manager Kernel] Output hardware sample rate changed externally: {}Hz -> {}Hz",
                        self.topology.sample_rate,
                        new_rate
                    );
                    self.output_health.hardware_sample_rate_change = Some(new_rate);
                }
            }
            ThreadEvent::PlaybackStats {
                output_generation,
                callback_count,
                buffer_fill_percent,
                stream_error_count,
                frames_received,
                frames_written,
                frames_dropped,
                effective_sample_rate,
                epoch,
            } => {
                if epoch != self.transport.playback_epoch
                    || output_generation != self.output_health.playback_output_generation
                {
                    return;
                }
                self.telemetry.playback_callback_count = callback_count;
                self.telemetry.playback_buffer_fill_percent = buffer_fill_percent;
                self.telemetry.playback_stream_error_count = stream_error_count;
                self.telemetry.playback_frames_received = frames_received;
                self.telemetry.playback_frames_written = frames_written;
                self.telemetry.playback_frames_dropped = frames_dropped;
                self.telemetry.playback_effective_sample_rate = effective_sample_rate;
            }
            ThreadEvent::PlaybackOutputMeter {
                peak_linear,
                clipping_detected,
                epoch,
            } => {
                if self.transport.playback_state == PlaybackState::Stopped
                    || epoch != self.transport.playback_epoch
                {
                    return;
                }
                self.telemetry.output_peak_linear = if peak_linear.is_finite() && peak_linear >= 0.0
                {
                    peak_linear
                } else {
                    0.0
                };
                self.telemetry.output_clipping_detected =
                    clipping_detected || !peak_linear.is_finite();
                self.fold_epoch_peak(peak_linear);
            }
            ThreadEvent::PlaybackDrained {
                epoch,
                epoch_peak_max,
                flush_gen,
            } => {
                if epoch != self.transport.playback_epoch {
                    return;
                }
                self.fold_epoch_peak(epoch_peak_max);
                if flush_gen < self.transport.flushes_sent {
                    return;
                }
                if flush_gen > self.transport.flushes_sent {
                    self.transport.gen_ahead_events =
                        self.transport.gen_ahead_events.wrapping_add(1);
                    log::warn!(
                        "[Manager Kernel] Drained receipt gen {flush_gen} exceeds sent {}; accepting",
                        self.transport.flushes_sent
                    );
                }
                self.transport.playback_state = PlaybackState::Stopped;
                self.reset_live_output_meter();
            }
            ThreadEvent::PlaybackUnderrun(underruns) => {
                self.telemetry.underruns = underruns;
                if underruns == 1 || (underruns <= 1000 && underruns.is_multiple_of(100)) {
                    log::warn!("[Manager Kernel] Playback underrun count: {underruns}");
                } else if underruns.is_multiple_of(10000) {
                    log::debug!("[Manager Kernel] Playback underrun count: {underruns}");
                }
            }
            ThreadEvent::ProcessingError(err) => {
                self.transport.playback_state = PlaybackState::Stopped;
                self.reset_live_output_meter();
                if !self.health.worker_death_poisoned {
                    self.health.last_error = Some(err);
                }
            }
            ThreadEvent::ProcessingWarning(warning) => {
                log::warn!("[Manager Kernel] Processing warning: {warning}");
                if !self.health.worker_death_poisoned {
                    self.health.last_error = Some(warning);
                }
            }
            ThreadEvent::ThreadPanic(thread_name) => {
                self.transport.playback_state = PlaybackState::Stopped;
                self.reset_live_output_meter();
                if !self.health.worker_death_poisoned {
                    self.health.last_error = Some(format!("Thread panicked: {thread_name}"));
                }
            }
            ThreadEvent::PositionUpdate(position) => {
                let seek_in_flight = matches!(
                    self.in_flight,
                    Some(
                        InFlightTransaction::DispatchingSeek { .. }
                            | InFlightTransaction::SeekingDecoder { .. }
                    )
                );
                if position.is_finite()
                    && self.transport.playback_state != PlaybackState::Stopped
                    && !self.transport.seeking
                    && !seek_in_flight
                {
                    let latency_sec = if self.topology.sample_rate > 0
                        && self.cfg.latency_compensation_enabled
                        && !self.topology.processing_bypassed
                    {
                        self.topology.plugin_latency_samples as f64
                            / f64::from(self.topology.sample_rate)
                    } else {
                        0.0
                    };
                    self.transport.position = (position - latency_sec).max(0.0);
                }
            }
            ThreadEvent::SeekComplete => match &mut self.in_flight {
                Some(
                    InFlightTransaction::DispatchingSeek {
                        saw_seek_complete, ..
                    }
                    | InFlightTransaction::SeekingDecoder {
                        saw_seek_complete, ..
                    },
                ) => {
                    *saw_seek_complete = true;
                }
                _ => self.clear_seeking(),
            },
            ThreadEvent::PluginLatencyUpdate(latency_samples) => {
                let old_latency = self.topology.plugin_latency_samples;
                self.topology.plugin_latency_samples = latency_samples;
                if self.topology.sample_rate > 0
                    && self.cfg.latency_compensation_enabled
                    && old_latency != latency_samples
                {
                    let delta_sec = (latency_samples as f64 - old_latency as f64)
                        / f64::from(self.topology.sample_rate);
                    self.transport.position = (self.transport.position - delta_sec).max(0.0);
                }
            }
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
            ThreadEvent::IsolatedExternalPluginWorkerStatuses(statuses) => {
                self.telemetry.isolated_external_plugin_worker_statuses = statuses;
            }
        }
    }

    /// Fold an out-of-band `PlaybackStopAck` directly into state (compatibility helper).
    pub fn fold_stop_ack(&mut self, ack: &PlaybackStopAck) -> bool {
        let mut projected = self.project_engine_state();
        if apply_stop_ack(&mut projected, ack) {
            self.telemetry.playback_peak_max_linear = projected.playback_peak_max_linear;
            self.state_dirty = true;
            true
        } else {
            false
        }
    }
}

fn execute_linear_phase_eq_op(
    plugin_index: usize,
    op: LinearPhaseEqOp,
    data: Arc<dyn Any + Send + Sync>,
) -> ManagerResponse {
    let Ok(handle) = Arc::downcast::<LinearPhaseEqControlHandle>(data) else {
        return ManagerResponse::Error(format!(
            "plugin index {plugin_index} is not a linear-phase EQ"
        ));
    };
    match op {
        LinearPhaseEqOp::Request {
            band_index,
            new_band,
        } => {
            let Ok(accepted) = handle.try_accepted_snapshot() else {
                return ManagerResponse::Error(
                    "linear-phase EQ accepted snapshot busy; retry later".to_string(),
                );
            };
            let prepared = match LinearPhaseEqPlugin::prepare_band_update(
                &accepted.snapshot,
                band_index,
                new_band,
            ) {
                Ok(prepared) => prepared,
                Err(reason) => return ManagerResponse::Error(reason),
            };
            match handle.try_submit(prepared) {
                Ok(()) => ManagerResponse::Ok,
                Err(reason) => ManagerResponse::Error(reason),
            }
        }
        LinearPhaseEqOp::Cancel => {
            handle.request_cancel();
            ManagerResponse::Ok
        }
        LinearPhaseEqOp::Status => ManagerResponse::LinearPhaseEqStatus(handle.control_status()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::kernel::VirtualClock;
    use serde_json::json;

    fn file_src(name: &str) -> AudioSource {
        AudioSource::File(PathBuf::from(name))
    }

    fn new_kernel(driver_mode: bool) -> (ManagerKernel, VirtualClock) {
        let clock = VirtualClock::new();
        let config = EngineConfig {
            driver_mode,
            output_sample_rate: 48_000,
            input_channels: 2,
            output_channels: 2,
            ..EngineConfig::default()
        };
        let kernel = ManagerKernel::from_config(&config, clock.now());
        (kernel, clock)
    }

    #[test]
    fn play_send_ok_vs_send_fail_preserves_exact_flush_and_attempt_counters() {
        let (mut k, mut clock) = new_kernel(false);

        // 1. SEND-FAIL must NOT advance flushes_sent, decoder_attempt, or playback_epoch.
        let eff = k.step(
            ManagerInput::Command {
                id: 1,
                command: ManagerCommand::Play(file_src("/a.wav")),
            },
            clock.now(),
        );
        let ManagerEffect::DispatchDecoder { op_id, .. } = eff[0] else {
            panic!("expected DispatchDecoder, got {eff:?}");
        };
        let eff = k.step(
            ManagerInput::DispatchOutcome {
                op_id,
                result: Err("queue full".into()),
            },
            clock.now(),
        );
        assert_eq!(k.transport.flushes_sent, 0);
        assert_eq!(k.transport.decoder_attempt, 0);
        assert_eq!(k.transport.playback_epoch, 0);
        assert!(matches!(
            &eff[0],
            ManagerEffect::Reply {
                id: 1,
                response: ManagerResponse::Error(msg)
            } if msg == "queue full"
        ));

        // 2. SEND-OK followed by ACK timeout MUST advance flushes_sent & decoder_attempt,
        //    cancel the attempt, and NOT advance playback_epoch!
        let eff = k.step(
            ManagerInput::Command {
                id: 2,
                command: ManagerCommand::Play(file_src("/a.wav")),
            },
            clock.now(),
        );
        let ManagerEffect::DispatchDecoder { op_id, .. } = eff[0] else {
            panic!("expected DispatchDecoder");
        };
        assert!(
            k.step(
                ManagerInput::DispatchOutcome {
                    op_id,
                    result: Ok(())
                },
                clock.now()
            )
            .is_empty()
        );
        assert_eq!(k.transport.flushes_sent, 1);
        assert_eq!(k.transport.decoder_attempt, 1);
        assert_eq!(k.transport.playback_epoch, 0);

        clock.advance(Duration::from_millis(DECODER_COMMAND_TIMEOUT_MS));
        let eff = k.step(ManagerInput::Tick, clock.now());
        assert!(
            eff.iter()
                .any(|e| matches!(e, ManagerEffect::CancelDecodeAttempt(1)))
        );
        assert_eq!(k.transport.playback_epoch, 0);
        assert_eq!(k.transport.playback_state, PlaybackState::Stopped);

        // 3. SEND-OK + ACK-OK + PlaybackResume-OK advances playback_epoch to 1.
        let eff = k.step(
            ManagerInput::Command {
                id: 3,
                command: ManagerCommand::Play(file_src("/b.wav")),
            },
            clock.now(),
        );
        let ManagerEffect::DispatchDecoder { op_id, .. } = eff[0] else {
            panic!("expected DispatchDecoder");
        };
        k.step(
            ManagerInput::DispatchOutcome {
                op_id,
                result: Ok(()),
            },
            clock.now(),
        );
        let eff = k.step(
            ManagerInput::DecoderReply {
                op_id,
                response: DecoderResponse::Ok,
            },
            clock.now(),
        );
        let ManagerEffect::DispatchPlayback {
            op_id: resume_op,
            command: PlaybackCommand::Resume { epoch: 1 },
        } = eff[0]
        else {
            panic!("expected PlaybackCommand::Resume(1), got {eff:?}");
        };
        let eff = k.step(
            ManagerInput::DispatchOutcome {
                op_id: resume_op,
                result: Ok(()),
            },
            clock.now(),
        );
        assert!(matches!(
            eff.as_slice(),
            [ManagerEffect::Reply {
                id: 3,
                response: ManagerResponse::Ok
            }]
        ));
        assert_eq!(k.transport.flushes_sent, 2);
        assert_eq!(k.transport.decoder_attempt, 2);
        assert_eq!(k.transport.playback_epoch, 1);
        assert_eq!(k.transport.playback_state, PlaybackState::Playing);
    }

    #[test]
    fn driver_mode_pause_from_stopped_and_rollback_on_decoder_failure() {
        let (mut k, clock) = new_kernel(true);

        // In driver_mode, Pause from Stopped sends PlaybackPause then DecoderPause.
        let eff = k.step(
            ManagerInput::Command {
                id: 1,
                command: ManagerCommand::Pause,
            },
            clock.now(),
        );
        let ManagerEffect::DispatchPlayback {
            op_id: pb_op,
            command: PlaybackCommand::Pause,
        } = eff[0]
        else {
            panic!("expected PlaybackCommand::Pause, got {eff:?}");
        };
        let eff = k.step(
            ManagerInput::DispatchOutcome {
                op_id: pb_op,
                result: Ok(()),
            },
            clock.now(),
        );
        let ManagerEffect::DispatchDecoder {
            op_id: dec_op,
            command: DecoderCommand::Pause,
            ..
        } = eff[0]
        else {
            panic!("expected DecoderCommand::Pause, got {eff:?}");
        };
        k.step(
            ManagerInput::DispatchOutcome {
                op_id: dec_op,
                result: Ok(()),
            },
            clock.now(),
        );
        // Simulate DecoderPause error: must roll back via PlaybackCommand::Resume { epoch: 0 }!
        let eff = k.step(
            ManagerInput::DecoderReply {
                op_id: dec_op,
                response: DecoderResponse::Error("hal locked".into()),
            },
            clock.now(),
        );
        assert!(eff.iter().any(|e| matches!(
            e,
            ManagerEffect::SendPlaybackBestEffort(PlaybackCommand::Resume { epoch: 0 })
        )));
        assert_eq!(k.transport.playback_state, PlaybackState::Stopped);
    }

    #[test]
    fn stop_timeout_stashes_id_and_folds_late_stop_ack_without_loss() {
        let (mut k, mut clock) = new_kernel(false);
        k.transport.playback_state = PlaybackState::Playing;
        k.transport.playback_epoch = 4;
        k.telemetry.playback_peak_max_linear = 0.25;

        let eff = k.step(
            ManagerInput::Command {
                id: 10,
                command: ManagerCommand::Stop,
            },
            clock.now(),
        );
        let ManagerEffect::DispatchDecoder {
            op_id: dec_op,
            command: DecoderCommand::Stop,
            ..
        } = eff[1]
        else {
            panic!("expected DecoderCommand::Stop, got {eff:?}");
        };
        k.step(
            ManagerInput::DispatchOutcome {
                op_id: dec_op,
                result: Ok(()),
            },
            clock.now(),
        );
        let eff = k.step(
            ManagerInput::DecoderReply {
                op_id: dec_op,
                response: DecoderResponse::Ok,
            },
            clock.now(),
        );
        let ManagerEffect::DispatchPlaybackStop { stop_id } = eff[0] else {
            panic!("expected DispatchPlaybackStop, got {eff:?}");
        };
        k.step(
            ManagerInput::DispatchOutcome {
                op_id: stop_id,
                result: Ok(()),
            },
            clock.now(),
        );

        // Expire Stop Ack deadline.
        clock.advance(Duration::from_millis(PLAYBACK_STOP_ACK_TIMEOUT_MS));
        let eff = k.step(ManagerInput::Tick, clock.now());
        assert!(matches!(
            eff.as_slice(),
            [ManagerEffect::Reply {
                id: 10,
                response: ManagerResponse::Ok
            }]
        ));
        assert_eq!(k.transport.playback_state, PlaybackState::Stopped);
        assert!(
            k.health
                .last_error
                .as_deref()
                .unwrap()
                .contains("Timed out waiting for playback Stop acknowledgment")
        );

        // Late StopAck arrives later on the same epoch -> peak folds cleanly!
        k.step(
            ManagerInput::PlaybackStopAck {
                stop_id,
                ack: PlaybackStopAck {
                    epoch: 4,
                    epoch_peak_max: 0.91,
                },
            },
            clock.now(),
        );
        assert_eq!(k.telemetry.playback_peak_max_linear, 0.91);
    }

    #[test]
    fn shutdown_preempts_in_flight_host_build_immediately() {
        let (mut k, clock) = new_kernel(false);

        let eff = k.step(
            ManagerInput::Command {
                id: 1,
                command: ManagerCommand::UpdatePluginChain(vec![PluginConfig::new(
                    "gain",
                    json!({"gain_db": -3.0}),
                )]),
            },
            clock.now(),
        );
        assert!(matches!(eff[0], ManagerEffect::SpawnHostBuild { .. }));
        assert!(!k.is_idle());

        // Enqueue GetState behind the slow build, then send Shutdown!
        assert!(
            k.step(
                ManagerInput::Command {
                    id: 2,
                    command: ManagerCommand::GetState
                },
                clock.now()
            )
            .is_empty()
        );
        let eff = k.step(
            ManagerInput::Command {
                id: 3,
                command: ManagerCommand::Shutdown,
            },
            clock.now(),
        );
        assert_eq!(
            k.lifecycle,
            ManagerLifecycle::ShuttingDown { reply_id: Some(3) }
        );
        assert!(eff.iter().any(|e| matches!(
            e,
            ManagerEffect::Reply {
                id: 1,
                response: ManagerResponse::Error(_)
            }
        )));
        assert!(eff.iter().any(|e| matches!(
            e,
            ManagerEffect::Reply {
                id: 2,
                response: ManagerResponse::Error(_)
            }
        )));
        assert!(
            eff.iter()
                .any(|e| matches!(e, ManagerEffect::ShutdownWorkers { reply_id: Some(3) }))
        );
    }

    #[test]
    fn topology_stale_host_retries_twice_and_reconfigures_playback_with_bypass() {
        let (mut k, clock) = new_kernel(false);

        let eff = k.step(
            ManagerInput::Command {
                id: 1,
                command: ManagerCommand::UpdatePluginChain(vec![PluginConfig::new(
                    "gain",
                    json!({"gain_db": 0.0}),
                )]),
            },
            clock.now(),
        );
        let ManagerEffect::SpawnHostBuild { build_id: b1, .. } = eff[0] else {
            panic!("expected SpawnHostBuild");
        };

        // Build 1 succeeds with 96kHz / 2ch, but processing rejects commit as stale!
        let eff = k.step(
            ManagerInput::HostBuildCompleted {
                build_id: b1,
                result: Ok((
                    BuiltHostArtifact::Simulated {
                        output_channels: 2,
                        output_sample_rate: 96_000,
                        latency_samples: 128,
                    },
                    Vec::new(),
                )),
            },
            clock.now(),
        );
        let ManagerEffect::DispatchSimulatedHostCommit { op_id: c1, .. } = eff[0] else {
            panic!("expected DispatchSimulatedHostCommit");
        };
        k.step(
            ManagerInput::HostCommitDispatched {
                op_id: c1,
                result: Ok(1),
            },
            clock.now(),
        );
        let eff = k.step(
            ManagerInput::ProcessingReply {
                op_id: c1,
                response: ProcessingResponse::Error(
                    "stale prepared host update: active host changed before commit".into(),
                ),
            },
            clock.now(),
        );
        // Must automatically trigger retry build b2!
        let ManagerEffect::SpawnHostBuild { build_id: b2, .. } = eff[0] else {
            panic!("expected retry SpawnHostBuild, got {eff:?}");
        };
        let eff = k.step(
            ManagerInput::HostBuildCompleted {
                build_id: b2,
                result: Ok((
                    BuiltHostArtifact::Simulated {
                        output_channels: 2,
                        output_sample_rate: 96_000,
                        latency_samples: 128,
                    },
                    Vec::new(),
                )),
            },
            clock.now(),
        );
        let ManagerEffect::DispatchSimulatedHostCommit { op_id: c2, .. } = eff[0] else {
            panic!("expected DispatchSimulatedHostCommit");
        };
        k.step(
            ManagerInput::HostCommitDispatched {
                op_id: c2,
                result: Ok(2),
            },
            clock.now(),
        );
        let eff = k.step(
            ManagerInput::ProcessingReply {
                op_id: c2,
                response: ProcessingResponse::PluginChainUpdated {
                    generation: 2,
                    output_channels: 2,
                    output_sample_rate: 96_000,
                    previous_latency_samples: 0,
                    latency_samples: 128,
                    latency_changed: true,
                },
            },
            clock.now(),
        );
        let ManagerEffect::DispatchPlaybackReconfigure {
            reconf_id,
            sample_rate: 96_000,
            channels: 2,
        } = eff[0]
        else {
            panic!("expected DispatchPlaybackReconfigure(96000, 2), got {eff:?}");
        };
        k.step(
            ManagerInput::DispatchOutcome {
                op_id: reconf_id,
                result: Ok(()),
            },
            clock.now(),
        );
        let eff = k.step(
            ManagerInput::PlaybackReconfigureReply {
                reconf_id,
                result: Ok(PlaybackConfiguration {
                    sample_rate: 96_000,
                    channels: 2,
                    output_generation: 7,
                }),
            },
            clock.now(),
        );
        assert!(matches!(
            eff.as_slice(),
            [ManagerEffect::Reply {
                id: 1,
                response: ManagerResponse::Ok
            }]
        ));
        assert_eq!(k.topology.sample_rate, 96_000);
        assert_eq!(k.output_health.playback_output_generation, 7);
    }

    #[test]
    fn worker_death_mid_play_open_preserves_poison_and_rejects_late_decoder_ok() {
        let (mut k, clock) = new_kernel(false);

        let eff = k.step(
            ManagerInput::Command {
                id: 1,
                command: ManagerCommand::Play(file_src("/track.wav")),
            },
            clock.now(),
        );
        let ManagerEffect::DispatchDecoder { op_id, .. } = eff[0] else {
            panic!("expected DispatchDecoder");
        };
        k.step(
            ManagerInput::DispatchOutcome {
                op_id,
                result: Ok(()),
            },
            clock.now(),
        );

        // Another worker dies while OpeningDecoder is still awaiting DecoderReply!
        k.step(
            ManagerInput::WorkerDied {
                worker: "processing",
                kind: WorkerDeathKind::Panicked,
                retained_peak: Some(0.5),
            },
            clock.now(),
        );
        assert!(k.health.worker_death_poisoned);
        assert_eq!(
            k.health.last_error.as_deref(),
            Some("worker dead (processing): panicked")
        );

        // Late DecoderReply::Ok must NOT unpoison, clear last_error, or start Playing!
        let eff = k.step(
            ManagerInput::DecoderReply {
                op_id,
                response: DecoderResponse::Ok,
            },
            clock.now(),
        );
        assert!(eff.iter().any(|e| matches!(
            e,
            ManagerEffect::Reply {
                id: 1,
                response: ManagerResponse::Error(msg)
            } if msg == POISON_REFUSAL
        )));
        assert_eq!(k.transport.playback_state, PlaybackState::Stopped);
        assert_eq!(
            k.health.last_error.as_deref(),
            Some("worker dead (processing): panicked")
        );
    }

    #[test]
    fn seek_complete_before_decoder_reply_clears_seeking_immediately() {
        let (mut k, clock) = new_kernel(false);

        // Start playback
        let eff = k.step(
            ManagerInput::Command {
                id: 1,
                command: ManagerCommand::Play(file_src("/track.wav")),
            },
            clock.now(),
        );
        let ManagerEffect::DispatchDecoder { op_id, .. } = eff[0] else {
            unreachable!();
        };
        k.step(
            ManagerInput::DispatchOutcome {
                op_id,
                result: Ok(()),
            },
            clock.now(),
        );
        let eff = k.step(
            ManagerInput::DecoderReply {
                op_id,
                response: DecoderResponse::Ok,
            },
            clock.now(),
        );
        let ManagerEffect::DispatchPlayback { op_id: pop, .. } = eff[0] else {
            unreachable!();
        };
        k.step(
            ManagerInput::DispatchOutcome {
                op_id: pop,
                result: Ok(()),
            },
            clock.now(),
        );
        let attempt = k.transport.decoder_attempt;

        // Issue Seek(5.0)
        let eff = k.step(
            ManagerInput::Command {
                id: 2,
                command: ManagerCommand::Seek(5.0),
            },
            clock.now(),
        );
        let ManagerEffect::DispatchDecoder { op_id: seek_op, .. } = eff[0] else {
            unreachable!();
        };
        k.step(
            ManagerInput::DispatchOutcome {
                op_id: seek_op,
                result: Ok(()),
            },
            clock.now(),
        );

        // Stale pre-seek PositionUpdate(0.5) and SeekComplete arrive BEFORE DecoderReply::Ok
        k.step(
            ManagerInput::ThreadEvent(ThreadEvent::DecoderTagged {
                attempt,
                event: Box::new(ThreadEvent::PositionUpdate(0.5)),
            }),
            clock.now(),
        );
        k.step(
            ManagerInput::ThreadEvent(ThreadEvent::DecoderTagged {
                attempt,
                event: Box::new(ThreadEvent::SeekComplete),
            }),
            clock.now(),
        );

        // Now DecoderReply::Ok arrives: seeking must already be false and position == 5.0!
        k.step(
            ManagerInput::DecoderReply {
                op_id: seek_op,
                response: DecoderResponse::Ok,
            },
            clock.now(),
        );
        assert!(!k.transport.seeking);
        assert!((k.transport.position - 5.0).abs() < 1e-9);
    }
}

//! Pure, zero-I/O Hierarchical Finite State Machine (HFSM) for the audio engine.
//!
//! This module models the authoritative top-level engine lifecycle, orthogonal
//! transport/topology/control regions, in-band `StreamSeq` fencing, and strict
//! transition guards as a pure reducer:
//!
//! `step(&mut EngineLifecycle, FsmEvent) -> Vec<FsmEffect>`
//!
//! Because `step()` performs no I/O, locking, or sleeping, every transition and
//! invariant can be exhaustively verified under randomized command and worker
//! event interleavings.

use crate::decoder::AudioSource;
use crate::engine::PluginConfig;

/// Monotonic in-band stream sequence number replacing out-of-band flush counters.
///
/// Every stream-resetting transition (`Play`, `PlayAt`, `Seek`, `Stop`) allocates
/// a strictly greater `StreamSeq`. Any worker event tagged with `seq < active_seq`
/// is stale and unconditionally fenced out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct StreamSeq(pub u64);

impl StreamSeq {
    /// Allocate the next strictly greater sequence number.
    #[expect(
        clippy::should_implement_trait,
        reason = "StreamSeq::next is an inherent monotonic counter advance, not an Iterator adapter; call sites use it to allocate the next sequence"
    )]
    #[must_use]
    #[inline]
    pub fn next(&mut self) -> Self {
        self.0 = self.0.wrapping_add(1);
        *self
    }
}

/// Authoritative top-level engine lifecycle.
#[derive(Debug, Clone, PartialEq)]
pub enum EngineLifecycle {
    Initializing,
    Running(RunningState),
    Poisoned(PoisonedState),
    ShuttingDown { reply_id: Option<u64> },
    Terminated,
}

impl EngineLifecycle {
    /// Construct a fresh lifecycle in `Initializing`.
    #[must_use]
    pub fn new() -> Self {
        Self::Initializing
    }
}

impl Default for EngineLifecycle {
    fn default() -> Self {
        Self::new()
    }
}

/// Active running state composed of three orthogonal regions.
#[derive(Debug, Clone, PartialEq)]
pub struct RunningState {
    pub transport: TransportState,
    pub topology: TopologyState,
    pub control: ControlState,
    pub next_stream_seq: StreamSeq,
    pub last_error: Option<String>,
}

/// Terminal poisoned state after a worker thread dies or is quarantined.
/// Preserves the forensic death message and monotonic peak record.
#[derive(Debug, Clone, PartialEq)]
pub struct PoisonedState {
    pub death_reason: String,
    pub peak_max: f32,
    pub peak_record_complete: bool,
    pub last_stream_seq: StreamSeq,
    pub topology: TopologyState,
    pub control: ControlState,
}

/// Drain phase while playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrainPhase {
    Streaming,
    DecoderEosDraining,
}

/// Seek phase while playing or paused.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SeekPhase {
    Idle,
    Seeking { target_pos: f64 },
}

/// Region A: Transport state — illegal combinations (e.g. `Stopped` with `seeking`,
/// `Paused` without a source) are unrepresentable by construction.
#[derive(Debug, Clone, PartialEq)]
pub enum TransportState {
    Stopped {
        last_peak_max: f32,
        last_stream_seq: StreamSeq,
    },
    Starting {
        source: AudioSource,
        target_pos: f64,
        stream_seq: StreamSeq,
        was_paused: bool,
    },
    Playing {
        source: AudioSource,
        stream_seq: StreamSeq,
        position: f64,
        queued_next: Option<AudioSource>,
        drain: DrainPhase,
        seek: SeekPhase,
        peak_max: f32,
    },
    Paused {
        source: AudioSource,
        stream_seq: StreamSeq,
        position: f64,
        queued_next: Option<AudioSource>,
        decoder_eos: bool,
        seek: SeekPhase,
        peak_max: f32,
    },
    Stopping {
        stream_seq: StreamSeq,
        peak_max: f32,
    },
}

impl TransportState {
    /// Current active `StreamSeq` for this transport state.
    #[must_use]
    pub fn stream_seq(&self) -> StreamSeq {
        match self {
            Self::Stopped {
                last_stream_seq, ..
            } => *last_stream_seq,
            Self::Starting { stream_seq, .. }
            | Self::Playing { stream_seq, .. }
            | Self::Paused { stream_seq, .. }
            | Self::Stopping { stream_seq, .. } => *stream_seq,
        }
    }

    /// Current latched peak max linear value.
    #[must_use]
    pub fn peak_max(&self) -> f32 {
        match self {
            Self::Stopped { last_peak_max, .. } => *last_peak_max,
            Self::Starting { .. } => 0.0,
            Self::Playing { peak_max, .. }
            | Self::Paused { peak_max, .. }
            | Self::Stopping { peak_max, .. } => *peak_max,
        }
    }
}

/// Region B: Topology & Output Clock — single source of truth for effective rate/channels.
#[derive(Debug, Clone, PartialEq)]
pub struct TopologyState {
    pub host_generation: u64,
    pub output_generation: u64,
    pub bypassed: bool,
    pub input_sample_rate: u32,
    pub host_output_sample_rate: u32,
    pub host_output_channels: usize,
    pub playback_sample_rate: u32,
    pub playback_channels: usize,
    pub max_output_channels: usize,
    pub plugin_latency_samples: usize,
    /// Single-slot priority-coalescing pending config reload (higher priority wins).
    pub pending_reload: Option<(u8, Vec<PluginConfig>)>,
}

impl TopologyState {
    #[must_use]
    pub fn new(
        input_sample_rate: u32,
        host_output_sample_rate: u32,
        host_output_channels: usize,
        max_output_channels: usize,
    ) -> Self {
        let playback_channels = if max_output_channels > 0 {
            host_output_channels.min(max_output_channels)
        } else {
            host_output_channels
        };
        Self {
            host_generation: 0,
            output_generation: 0,
            bypassed: false,
            input_sample_rate,
            host_output_sample_rate,
            host_output_channels,
            playback_sample_rate: host_output_sample_rate,
            playback_channels,
            max_output_channels,
            plugin_latency_samples: 0,
            pending_reload: None,
        }
    }

    /// Single invariant used by `TopologyCommitted`, `ParameterCommitted`, and `BypassProcessing`.
    #[inline]
    #[must_use]
    pub fn effective_output_rate(&self) -> u32 {
        if self.bypassed {
            self.input_sample_rate
        } else {
            self.host_output_sample_rate
        }
    }

    /// Effective playback channel count clamped to device capacity.
    #[inline]
    #[must_use]
    pub fn effective_playback_channels(&self) -> usize {
        if self.max_output_channels > 0 {
            self.host_output_channels.min(self.max_output_channels)
        } else {
            self.host_output_channels
        }
    }

    /// Emit a `ReconfigurePlayback` effect iff effective rate or channel count changed.
    fn sync_playback_effect(&self) -> Option<FsmEffect> {
        let target_rate = self.effective_output_rate();
        let target_channels = self.effective_playback_channels();
        if target_rate > 0
            && target_channels > 0
            && (target_rate != self.playback_sample_rate
                || target_channels != self.playback_channels)
        {
            Some(FsmEffect::ReconfigurePlayback {
                sample_rate: target_rate,
                channels: target_channels,
            })
        } else {
            None
        }
    }
}

/// Region C: Control parameters (orthogonal to transport & topology).
#[derive(Debug, Clone, PartialEq)]
pub struct ControlState {
    pub volume: f32,
    pub muted: bool,
}

impl Default for ControlState {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
        }
    }
}

/// Input events accepted by the pure HFSM reducer.
#[derive(Debug, Clone, PartialEq)]
pub enum FsmEvent {
    // Lifecycle
    InitSucceeded {
        topology: TopologyState,
        control: ControlState,
    },
    InitFailed(String),
    Shutdown {
        reply_id: Option<u64>,
    },
    ShutdownComplete,

    // Transport commands
    Play {
        source: AudioSource,
        position: f64,
    },
    Pause,
    Resume,
    Stop,
    Seek(f64),
    QueueNext(AudioSource),
    CancelNext,

    // Control commands
    SetVolume(f32),
    Mute(bool),

    // Topology commands / commits
    BypassProcessing(bool),
    TopologyCommitted {
        host_generation: u64,
        output_channels: usize,
        output_sample_rate: u32,
        latency_samples: usize,
    },
    ParameterCommitted {
        output_channels: usize,
        output_sample_rate: u32,
        latency_samples: usize,
    },
    ConfigReloadQueued {
        priority: u8,
        plugins: Vec<PluginConfig>,
    },

    // Worker events (tagged with StreamSeq or output_generation)
    DecoderStarted {
        seq: StreamSeq,
    },
    DecoderStartFailed {
        seq: StreamSeq,
        error: String,
    },
    DecoderEos {
        seq: StreamSeq,
    },
    DecoderGaplessTransition {
        seq: StreamSeq,
        source: AudioSource,
    },
    SeekComplete {
        seq: StreamSeq,
    },
    PositionUpdate {
        seq: StreamSeq,
        position: f64,
    },
    PlaybackMeter {
        seq: StreamSeq,
        peak_linear: f32,
    },
    PlaybackDrained {
        seq: StreamSeq,
        epoch_peak_max: f32,
    },
    PlaybackStopAck {
        seq: StreamSeq,
        epoch_peak_max: f32,
    },
    PlaybackReconfigured {
        output_generation: u64,
        sample_rate: u32,
        channels: usize,
    },
    PlaybackReconfigureFailed(String),
    WorkerDied {
        worker: &'static str,
        reason: String,
        retained_peak: Option<f32>,
    },
}

/// Side-effects emitted by the pure HFSM reducer for the runtime shell to execute.
#[derive(Debug, Clone, PartialEq)]
pub enum FsmEffect {
    DecoderPlay {
        source: AudioSource,
        position: f64,
        seq: StreamSeq,
    },
    DecoderPause,
    DecoderResume,
    DecoderSeek {
        position: f64,
        seq: StreamSeq,
    },
    DecoderQueueNext(AudioSource),
    DecoderCancelNext,
    DecoderStop {
        seq: StreamSeq,
    },
    ProcessingBypass(bool),
    ProcessingStop,
    PlaybackResume {
        seq: StreamSeq,
    },
    PlaybackPause,
    PlaybackStop {
        seq: StreamSeq,
    },
    PlaybackSetVolume(f32),
    PlaybackMute(bool),
    ReconfigurePlayback {
        sample_rate: u32,
        channels: usize,
    },
    ShutdownWorkers {
        reply_id: Option<u64>,
    },
    RejectCommand(&'static str),
}

fn fold_peak(current: f32, candidate: f32) -> f32 {
    if candidate.is_finite() && candidate > current {
        candidate
    } else {
        current
    }
}

/// Pure, deterministic state transition reducer.
pub fn step(lifecycle: &mut EngineLifecycle, event: FsmEvent) -> Vec<FsmEffect> {
    let mut effects = Vec::new();

    // Terminal state ignores all events.
    if matches!(lifecycle, EngineLifecycle::Terminated) {
        return effects;
    }

    // Handle ShutdownComplete from ShuttingDown.
    if let EngineLifecycle::ShuttingDown { .. } = lifecycle {
        if matches!(event, FsmEvent::ShutdownComplete) {
            *lifecycle = EngineLifecycle::Terminated;
        }
        return effects;
    }

    // Handle Initializing phase.
    if matches!(lifecycle, EngineLifecycle::Initializing) {
        match event {
            FsmEvent::InitSucceeded { topology, control } => {
                *lifecycle = EngineLifecycle::Running(RunningState {
                    transport: TransportState::Stopped {
                        last_peak_max: 0.0,
                        last_stream_seq: StreamSeq(0),
                    },
                    topology,
                    control,
                    next_stream_seq: StreamSeq(0),
                    last_error: None,
                });
            }
            FsmEvent::InitFailed(_) | FsmEvent::Shutdown { .. } => {
                *lifecycle = EngineLifecycle::Terminated;
            }
            _ => {
                effects.push(FsmEffect::RejectCommand("Engine is still initializing"));
            }
        }
        return effects;
    }

    // Global Shutdown transition from Running or Poisoned.
    if let FsmEvent::Shutdown { reply_id } = event {
        *lifecycle = EngineLifecycle::ShuttingDown { reply_id };
        effects.push(FsmEffect::ShutdownWorkers { reply_id });
        return effects;
    }

    // Handle Poisoned state: forensic record is immutable, only Stop & Shutdown allowed.
    if let EngineLifecycle::Poisoned(poisoned) = lifecycle {
        match event {
            FsmEvent::Stop => {
                let seq = poisoned.last_stream_seq.next();
                effects.push(FsmEffect::DecoderStop { seq });
                effects.push(FsmEffect::ProcessingStop);
                effects.push(FsmEffect::PlaybackStop { seq });
            }
            FsmEvent::PlaybackDrained {
                seq,
                epoch_peak_max,
            }
            | FsmEvent::PlaybackStopAck {
                seq,
                epoch_peak_max,
            } => {
                if seq == poisoned.last_stream_seq {
                    poisoned.peak_max = fold_peak(poisoned.peak_max, epoch_peak_max);
                }
            }
            FsmEvent::WorkerDied {
                retained_peak: Some(peak),
                ..
            } => {
                poisoned.peak_max = fold_peak(poisoned.peak_max, peak);
            }
            FsmEvent::Play { .. }
            | FsmEvent::Pause
            | FsmEvent::Resume
            | FsmEvent::Seek(_)
            | FsmEvent::QueueNext(_)
            | FsmEvent::CancelNext
            | FsmEvent::SetVolume(_)
            | FsmEvent::Mute(_)
            | FsmEvent::BypassProcessing(_)
            | FsmEvent::TopologyCommitted { .. }
            | FsmEvent::ParameterCommitted { .. }
            | FsmEvent::ConfigReloadQueued { .. } => {
                effects.push(FsmEffect::RejectCommand(
                    "Engine is poisoned by a dead worker; recreate the engine",
                ));
            }
            _ => {}
        }
        return effects;
    }

    // Main Running state reducer.
    let EngineLifecycle::Running(running) = lifecycle else {
        unreachable!();
    };

    // Worker death transitions Running -> Poisoned immediately, halting all surviving workers.
    if let FsmEvent::WorkerDied {
        worker,
        reason,
        retained_peak,
    } = event
    {
        let mut peak_max = running.transport.peak_max();
        if let Some(peak) = retained_peak {
            peak_max = fold_peak(peak_max, peak);
        }
        let seq = running.next_stream_seq.next();
        let mut topology = running.topology.clone();
        topology.pending_reload = None;
        let control = running.control.clone();
        *lifecycle = EngineLifecycle::Poisoned(PoisonedState {
            death_reason: format!("worker dead ({worker}): {reason}"),
            peak_max,
            peak_record_complete: false,
            last_stream_seq: seq,
            topology,
            control,
        });
        effects.push(FsmEffect::DecoderStop { seq });
        effects.push(FsmEffect::ProcessingStop);
        effects.push(FsmEffect::PlaybackStop { seq });
        return effects;
    }

    match event {
        // ---- Transport commands ----
        FsmEvent::Play { source, position } => {
            let was_paused = matches!(running.transport, TransportState::Paused { .. });
            let seq = running.next_stream_seq.next();
            running.transport = TransportState::Starting {
                source: source.clone(),
                target_pos: position.max(0.0),
                stream_seq: seq,
                was_paused,
            };
            running.last_error = None;
            effects.push(FsmEffect::DecoderPlay {
                source,
                position: position.max(0.0),
                seq,
            });
        }
        FsmEvent::Pause => match &mut running.transport {
            TransportState::Playing {
                source,
                stream_seq,
                position,
                queued_next,
                drain,
                seek,
                peak_max,
            } => {
                running.transport = TransportState::Paused {
                    source: source.clone(),
                    stream_seq: *stream_seq,
                    position: *position,
                    queued_next: queued_next.take(),
                    decoder_eos: *drain == DrainPhase::DecoderEosDraining,
                    seek: *seek,
                    peak_max: *peak_max,
                };
                effects.push(FsmEffect::PlaybackPause);
                effects.push(FsmEffect::DecoderPause);
            }
            TransportState::Paused { .. } => {
                // Idempotent no-op.
            }
            TransportState::Stopped { .. }
            | TransportState::Starting { .. }
            | TransportState::Stopping { .. } => {
                effects.push(FsmEffect::RejectCommand(
                    "Cannot pause when not playing",
                ));
            }
        },
        FsmEvent::Resume => match &mut running.transport {
            TransportState::Paused {
                source,
                stream_seq,
                position,
                queued_next,
                decoder_eos,
                seek,
                peak_max,
            } => {
                let seq = *stream_seq;
                let drain = if *decoder_eos {
                    DrainPhase::DecoderEosDraining
                } else {
                    DrainPhase::Streaming
                };
                running.transport = TransportState::Playing {
                    source: source.clone(),
                    stream_seq: seq,
                    position: *position,
                    queued_next: queued_next.take(),
                    drain,
                    seek: *seek,
                    peak_max: *peak_max,
                };
                effects.push(FsmEffect::DecoderResume);
                effects.push(FsmEffect::PlaybackResume { seq });
            }
            TransportState::Playing { .. } => {
                // Idempotent no-op.
            }
            TransportState::Stopped { .. }
            | TransportState::Starting { .. }
            | TransportState::Stopping { .. } => {
                effects.push(FsmEffect::RejectCommand(
                    "Cannot resume without an active paused source",
                ));
            }
        },
        FsmEvent::Stop => {
            let peak_max = running.transport.peak_max();
            let seq = running.next_stream_seq.next();
            running.transport = TransportState::Stopping {
                stream_seq: seq,
                peak_max,
            };
            effects.push(FsmEffect::DecoderStop { seq });
            effects.push(FsmEffect::ProcessingStop);
            effects.push(FsmEffect::PlaybackStop { seq });
        }
        FsmEvent::Seek(position) => {
            let pos = position.max(0.0);
            match &mut running.transport {
                TransportState::Playing {
                    source,
                    stream_seq,
                    position: cur_pos,
                    drain,
                    seek,
                    ..
                } => {
                    let seq = running.next_stream_seq.next();
                    *stream_seq = seq;
                    *cur_pos = pos;
                    *seek = SeekPhase::Seeking { target_pos: pos };
                    if *drain == DrainPhase::DecoderEosDraining {
                        // Decoder already closed at EOS: reopen via PlayAt.
                        let src = source.clone();
                        running.transport = TransportState::Starting {
                            source: src.clone(),
                            target_pos: pos,
                            stream_seq: seq,
                            was_paused: false,
                        };
                        effects.push(FsmEffect::DecoderPlay {
                            source: src,
                            position: pos,
                            seq,
                        });
                    } else {
                        effects.push(FsmEffect::DecoderSeek { position: pos, seq });
                    }
                }
                TransportState::Paused {
                    source,
                    stream_seq,
                    position: cur_pos,
                    decoder_eos,
                    seek,
                    ..
                } => {
                    let seq = running.next_stream_seq.next();
                    if *decoder_eos {
                        // Reopening from Paused at EOS transitions explicitly via Starting -> Playing.
                        let src = source.clone();
                        running.transport = TransportState::Starting {
                            source: src.clone(),
                            target_pos: pos,
                            stream_seq: seq,
                            was_paused: false,
                        };
                        effects.push(FsmEffect::DecoderPlay {
                            source: src,
                            position: pos,
                            seq,
                        });
                    } else {
                        *stream_seq = seq;
                        *cur_pos = pos;
                        *seek = SeekPhase::Seeking { target_pos: pos };
                        effects.push(FsmEffect::DecoderSeek { position: pos, seq });
                    }
                }
                TransportState::Stopped { .. }
                | TransportState::Starting { .. }
                | TransportState::Stopping { .. } => {
                    effects.push(FsmEffect::RejectCommand(
                        "Cannot seek when stopped or transitioning",
                    ));
                }
            }
        }
        FsmEvent::QueueNext(source) => match &mut running.transport {
            TransportState::Playing { queued_next, .. }
            | TransportState::Paused { queued_next, .. } => {
                *queued_next = Some(source.clone());
                effects.push(FsmEffect::DecoderQueueNext(source));
            }
            _ => {
                effects.push(FsmEffect::RejectCommand(
                    "Cannot queue next track without an active source",
                ));
            }
        },
        FsmEvent::CancelNext => {
            if let TransportState::Playing { queued_next, .. }
            | TransportState::Paused { queued_next, .. } = &mut running.transport
            {
                *queued_next = None;
            }
            effects.push(FsmEffect::DecoderCancelNext);
        }

        // ---- Control commands ----
        FsmEvent::SetVolume(vol) => {
            if vol.is_finite() && vol >= 0.0 {
                running.control.volume = vol;
                effects.push(FsmEffect::PlaybackSetVolume(vol));
            } else {
                effects.push(FsmEffect::RejectCommand("Invalid volume"));
            }
        }
        FsmEvent::Mute(muted) => {
            running.control.muted = muted;
            effects.push(FsmEffect::PlaybackMute(muted));
        }

        // ---- Topology commands & commits ----
        FsmEvent::BypassProcessing(bypass) => {
            running.topology.bypassed = bypass;
            effects.push(FsmEffect::ProcessingBypass(bypass));
            if let Some(reconf) = running.topology.sync_playback_effect() {
                effects.push(reconf);
            }
        }
        FsmEvent::TopologyCommitted {
            host_generation,
            output_channels,
            output_sample_rate,
            latency_samples,
        } => {
            if host_generation >= running.topology.host_generation {
                running.topology.host_generation = host_generation;
                running.topology.host_output_channels = output_channels;
                running.topology.host_output_sample_rate = output_sample_rate;
                running.topology.plugin_latency_samples = latency_samples;
                // Direct topology commit supersedes any queued background reload.
                running.topology.pending_reload = None;
                if let Some(reconf) = running.topology.sync_playback_effect() {
                    effects.push(reconf);
                }
            }
        }
        FsmEvent::ParameterCommitted {
            output_channels,
            output_sample_rate,
            latency_samples,
        } => {
            running.topology.host_output_channels = output_channels;
            running.topology.host_output_sample_rate = output_sample_rate;
            running.topology.plugin_latency_samples = latency_samples;
            if let Some(reconf) = running.topology.sync_playback_effect() {
                effects.push(reconf);
            }
        }
        FsmEvent::ConfigReloadQueued { priority, plugins } => {
            let replace = running
                .topology
                .pending_reload
                .as_ref()
                .is_none_or(|(existing_prio, _)| priority >= *existing_prio);
            if replace {
                running.topology.pending_reload = Some((priority, plugins));
            }
        }

        // ---- Worker events (strictly fenced by StreamSeq / output_generation) ----
        FsmEvent::DecoderStarted { seq } => {
            if let TransportState::Starting {
                source,
                target_pos,
                stream_seq,
                ..
            } = &running.transport
                && *stream_seq == seq
            {
                let src = source.clone();
                let pos = *target_pos;
                running.transport = TransportState::Playing {
                    source: src,
                    stream_seq: seq,
                    position: pos,
                    queued_next: None,
                    drain: DrainPhase::Streaming,
                    seek: SeekPhase::Idle,
                    peak_max: 0.0,
                };
                effects.push(FsmEffect::PlaybackResume { seq });
            }
        }
        FsmEvent::DecoderStartFailed { seq, error } => {
            if let TransportState::Starting { stream_seq, .. } = &running.transport
                && *stream_seq == seq
            {
                running.transport = TransportState::Stopped {
                    last_peak_max: 0.0,
                    last_stream_seq: seq,
                };
                running.last_error = Some(error);
            }
        }
        FsmEvent::DecoderEos { seq } => match &mut running.transport {
            TransportState::Playing {
                stream_seq, drain, ..
            } if *stream_seq == seq => {
                *drain = DrainPhase::DecoderEosDraining;
            }
            TransportState::Paused {
                stream_seq,
                decoder_eos,
                ..
            } if *stream_seq == seq => {
                *decoder_eos = true;
            }
            _ => {}
        },
        FsmEvent::DecoderGaplessTransition { seq, source } => match &mut running.transport {
            TransportState::Playing {
                source: cur_src,
                stream_seq,
                position,
                queued_next,
                drain,
                ..
            } if *stream_seq == seq => {
                *cur_src = source;
                *position = 0.0;
                *queued_next = None;
                *drain = DrainPhase::Streaming;
            }
            TransportState::Paused {
                source: cur_src,
                stream_seq,
                position,
                queued_next,
                decoder_eos,
                ..
            } if *stream_seq == seq => {
                *cur_src = source;
                *position = 0.0;
                *queued_next = None;
                *decoder_eos = false;
            }
            _ => {}
        },
        FsmEvent::SeekComplete { seq } => match &mut running.transport {
            TransportState::Playing {
                stream_seq, seek, ..
            }
            | TransportState::Paused {
                stream_seq, seek, ..
            } if *stream_seq == seq => {
                *seek = SeekPhase::Idle;
            }
            _ => {}
        },
        FsmEvent::PositionUpdate { seq, position } => {
            if let TransportState::Playing {
                stream_seq,
                position: cur_pos,
                seek: SeekPhase::Idle,
                ..
            } = &mut running.transport
                && *stream_seq == seq
                && position.is_finite()
                && position >= 0.0
            {
                *cur_pos = position;
            }
        }
        FsmEvent::PlaybackMeter { seq, peak_linear } => match &mut running.transport {
            TransportState::Playing {
                stream_seq,
                peak_max,
                ..
            }
            | TransportState::Paused {
                stream_seq,
                peak_max,
                ..
            }
            | TransportState::Stopping {
                stream_seq,
                peak_max,
            } if *stream_seq == seq => {
                *peak_max = fold_peak(*peak_max, peak_linear);
            }
            _ => {}
        },
        FsmEvent::PlaybackDrained {
            seq,
            epoch_peak_max,
        } => {
            if let TransportState::Playing {
                stream_seq,
                peak_max,
                ..
            } = &running.transport
                && *stream_seq == seq
            {
                let final_peak = fold_peak(*peak_max, epoch_peak_max);
                running.transport = TransportState::Stopped {
                    last_peak_max: final_peak,
                    last_stream_seq: seq,
                };
            }
        }
        FsmEvent::PlaybackStopAck {
            seq,
            epoch_peak_max,
        } => {
            if let TransportState::Stopping {
                stream_seq,
                peak_max,
            } = &running.transport
                && *stream_seq == seq
            {
                let final_peak = fold_peak(*peak_max, epoch_peak_max);
                running.transport = TransportState::Stopped {
                    last_peak_max: final_peak,
                    last_stream_seq: seq,
                };
            }
        }
        FsmEvent::PlaybackReconfigured {
            output_generation,
            sample_rate,
            channels,
        } => {
            if output_generation >= running.topology.output_generation {
                running.topology.output_generation = output_generation;
                running.topology.playback_sample_rate = sample_rate;
                running.topology.playback_channels = channels;
            }
        }
        FsmEvent::PlaybackReconfigureFailed(error) => {
            let peak_max = running.transport.peak_max();
            let seq = running.next_stream_seq.next();
            running.transport = TransportState::Stopped {
                last_peak_max: peak_max,
                last_stream_seq: seq,
            };
            running.last_error = Some(error);
            effects.push(FsmEffect::DecoderStop { seq });
            effects.push(FsmEffect::ProcessingStop);
            effects.push(FsmEffect::PlaybackStop { seq });
        }
        FsmEvent::InitSucceeded { .. }
        | FsmEvent::InitFailed(_)
        | FsmEvent::Shutdown { .. }
        | FsmEvent::ShutdownComplete
        | FsmEvent::WorkerDied { .. } => {}
    }

    effects
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn file_src(name: &str) -> AudioSource {
        AudioSource::File(PathBuf::from(name))
    }

    fn running_fsm() -> EngineLifecycle {
        let mut lc = EngineLifecycle::new();
        step(
            &mut lc,
            FsmEvent::InitSucceeded {
                topology: TopologyState::new(48_000, 48_000, 2, 2),
                control: ControlState::default(),
            },
        );
        lc
    }

    #[test]
    fn stale_stream_seq_events_never_corrupt_newer_stream() {
        let mut lc = running_fsm();
        // Start track A (seq 1).
        let eff = step(
            &mut lc,
            FsmEvent::Play {
                source: file_src("/a.flac"),
                position: 0.0,
            },
        );
        let seq_a = match &eff[0] {
            FsmEffect::DecoderPlay { seq, .. } => *seq,
            other => panic!("expected DecoderPlay, got {other:?}"),
        };
        step(&mut lc, FsmEvent::DecoderStarted { seq: seq_a });

        // Start track B (seq 2).
        let eff = step(
            &mut lc,
            FsmEvent::Play {
                source: file_src("/b.flac"),
                position: 0.0,
            },
        );
        let seq_b = match &eff[0] {
            FsmEffect::DecoderPlay { seq, .. } => *seq,
            other => panic!("expected DecoderPlay, got {other:?}"),
        };
        assert!(seq_b > seq_a);
        step(&mut lc, FsmEvent::DecoderStarted { seq: seq_b });

        // Late PlaybackDrained from track A (seq_a) must NOT stop track B!
        step(
            &mut lc,
            FsmEvent::PlaybackDrained {
                seq: seq_a,
                epoch_peak_max: 0.99,
            },
        );
        let EngineLifecycle::Running(r) = &lc else {
            panic!("expected Running");
        };
        assert!(matches!(
            r.transport,
            TransportState::Playing { stream_seq, .. } if stream_seq == seq_b
        ));
    }

    #[test]
    fn pause_rejected_when_stopped_and_seek_reopens_paused_eos() {
        let mut lc = running_fsm();
        assert_eq!(
            step(&mut lc, FsmEvent::Pause),
            vec![FsmEffect::RejectCommand("Cannot pause when not playing")]
        );
        assert_eq!(
            step(&mut lc, FsmEvent::Seek(10.0)),
            vec![FsmEffect::RejectCommand(
                "Cannot seek when stopped or transitioning"
            )]
        );

        // Play -> Started -> DecoderEos -> Pause -> Seek must reopen via DecoderPlay -> PlaybackResume.
        let eff = step(
            &mut lc,
            FsmEvent::Play {
                source: file_src("/a.flac"),
                position: 0.0,
            },
        );
        let FsmEffect::DecoderPlay { seq: seq1, .. } = eff[0] else {
            panic!("expected DecoderPlay");
        };
        step(&mut lc, FsmEvent::DecoderStarted { seq: seq1 });
        step(&mut lc, FsmEvent::DecoderEos { seq: seq1 });
        step(&mut lc, FsmEvent::Pause);

        let seek_eff = step(&mut lc, FsmEvent::Seek(5.0));
        let FsmEffect::DecoderPlay { seq: seq2, .. } = seek_eff[0] else {
            panic!("expected DecoderPlay on seek reopen from Paused EOS, got {seek_eff:?}");
        };
        assert!(seq2 > seq1);
        let start_eff = step(&mut lc, FsmEvent::DecoderStarted { seq: seq2 });
        assert_eq!(start_eff, vec![FsmEffect::PlaybackResume { seq: seq2 }]);
    }

    #[test]
    fn bypass_and_topology_share_single_effective_output_rate_invariant() {
        let mut lc = running_fsm();
        // Install a 2x resampler (48k -> 96k).
        let eff = step(
            &mut lc,
            FsmEvent::TopologyCommitted {
                host_generation: 1,
                output_channels: 2,
                output_sample_rate: 96_000,
                latency_samples: 512,
            },
        );
        assert_eq!(
            eff,
            vec![FsmEffect::ReconfigurePlayback {
                sample_rate: 96_000,
                channels: 2
            }]
        );
        step(
            &mut lc,
            FsmEvent::PlaybackReconfigured {
                output_generation: 1,
                sample_rate: 96_000,
                channels: 2,
            },
        );

        // Bypassing must switch playback back to input_sample_rate (48k).
        let eff = step(&mut lc, FsmEvent::BypassProcessing(true));
        assert_eq!(
            eff,
            vec![
                FsmEffect::ProcessingBypass(true),
                FsmEffect::ReconfigurePlayback {
                    sample_rate: 48_000,
                    channels: 2
                }
            ]
        );
        step(
            &mut lc,
            FsmEvent::PlaybackReconfigured {
                output_generation: 2,
                sample_rate: 48_000,
                channels: 2,
            },
        );

        // Unbypassing restores 96k.
        let eff = step(&mut lc, FsmEvent::BypassProcessing(false));
        assert_eq!(
            eff,
            vec![
                FsmEffect::ProcessingBypass(false),
                FsmEffect::ReconfigurePlayback {
                    sample_rate: 96_000,
                    channels: 2
                }
            ]
        );
    }

    #[test]
    fn exhaustive_randomized_hfsm_invariants_hold_over_10000_steps() {
        // Deterministic xorshift64 PRNG so failures are 100% reproducible.
        let mut rng: u64 = 0x507F_DA40_2026_1206;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for trial in 0..25 {
            let mut lc = running_fsm();
            let mut prev_seq = StreamSeq(0);
            let mut prev_peak_for_seq: Option<(StreamSeq, f32)> = None;
            let mut poisoned_reason: Option<String> = None;

            for _step_idx in 0..400 {
                let cur_seq = match &lc {
                    EngineLifecycle::Running(r) => r.transport.stream_seq(),
                    EngineLifecycle::Poisoned(p) => p.last_stream_seq,
                    _ => prev_seq,
                };
                // Pick a random sequence: sometimes current, sometimes stale, sometimes future.
                let rand_seq = match next_u64() % 4 {
                    0 => cur_seq,
                    1 => StreamSeq(cur_seq.0.saturating_sub(1)),
                    2 => StreamSeq(cur_seq.0.saturating_add(1)),
                    _ => StreamSeq(0),
                };

                let was_stopped = matches!(
                    &lc,
                    EngineLifecycle::Running(RunningState {
                        transport: TransportState::Stopped { .. },
                        ..
                    })
                );

                let ev = match next_u64() % 20 {
                    0 => FsmEvent::Play {
                        source: file_src("/track.flac"),
                        position: (next_u64() % 100) as f64,
                    },
                    1 => FsmEvent::Pause,
                    2 => FsmEvent::Resume,
                    3 => FsmEvent::Stop,
                    4 => FsmEvent::Seek((next_u64() % 200) as f64),
                    5 => FsmEvent::QueueNext(file_src("/next.flac")),
                    6 => FsmEvent::CancelNext,
                    7 => FsmEvent::SetVolume(((next_u64() % 150) as f32) / 100.0),
                    8 => FsmEvent::Mute((next_u64() & 1) == 0),
                    9 => FsmEvent::BypassProcessing((next_u64() & 1) == 0),
                    10 => FsmEvent::TopologyCommitted {
                        host_generation: (next_u64() % 10),
                        output_channels: [2, 6, 8][(next_u64() % 3) as usize],
                        output_sample_rate: [48_000, 96_000][(next_u64() % 2) as usize],
                        latency_samples: (next_u64() % 2048) as usize,
                    },
                    11 => FsmEvent::ParameterCommitted {
                        output_channels: [2, 6][(next_u64() % 2) as usize],
                        output_sample_rate: [48_000, 96_000][(next_u64() % 2) as usize],
                        latency_samples: (next_u64() % 1024) as usize,
                    },
                    12 => FsmEvent::DecoderStarted { seq: rand_seq },
                    13 => FsmEvent::DecoderStartFailed {
                        seq: rand_seq,
                        error: "open failed".into(),
                    },
                    14 => FsmEvent::DecoderEos { seq: rand_seq },
                    15 => FsmEvent::SeekComplete { seq: rand_seq },
                    16 => FsmEvent::PositionUpdate {
                        seq: rand_seq,
                        position: (next_u64() % 300) as f64,
                    },
                    17 => FsmEvent::PlaybackMeter {
                        seq: rand_seq,
                        peak_linear: ((next_u64() % 120) as f32) / 100.0,
                    },
                    18 => FsmEvent::PlaybackDrained {
                        seq: rand_seq,
                        epoch_peak_max: ((next_u64() % 120) as f32) / 100.0,
                    },
                    _ => {
                        if trial >= 20 && next_u64().is_multiple_of(40) {
                            FsmEvent::WorkerDied {
                                worker: "decoder",
                                reason: "panicked".into(),
                                retained_peak: Some(0.8),
                            }
                        } else {
                            FsmEvent::PlaybackStopAck {
                                seq: rand_seq,
                                epoch_peak_max: 0.5,
                            }
                        }
                    }
                };

                let _effects = step(&mut lc, ev);

                // Invariant 1: Stopped can NEVER transition directly to Paused.
                if was_stopped {
                    assert!(
                        !matches!(
                            &lc,
                            EngineLifecycle::Running(RunningState {
                                transport: TransportState::Paused { .. },
                                ..
                            })
                        ),
                        "Stopped transitioned directly to Paused!"
                    );
                }

                // Invariant 2: Monotonic next_stream_seq & effective_output_rate.
                match &lc {
                    EngineLifecycle::Running(r) => {
                        assert!(
                            poisoned_reason.is_none(),
                            "Poisoned engine illegally recovered to Running!"
                        );
                        assert!(r.next_stream_seq >= prev_seq);
                        prev_seq = r.next_stream_seq;
                        let expected_rate = if r.topology.bypassed {
                            r.topology.input_sample_rate
                        } else {
                            r.topology.host_output_sample_rate
                        };
                        assert_eq!(r.topology.effective_output_rate(), expected_rate);

                        // Invariant 3: peak_max is monotonically non-decreasing within one StreamSeq.
                        let s = r.transport.stream_seq();
                        let p = r.transport.peak_max();
                        if let Some((ps, pp)) = prev_peak_for_seq
                            && ps == s
                        {
                            assert!(p >= pp, "peak_max decreased within seq {s:?}: {pp} -> {p}");
                        }
                        prev_peak_for_seq = Some((s, p));
                    }
                    EngineLifecycle::Poisoned(p) => {
                        if let Some(ref reason) = poisoned_reason {
                            assert_eq!(
                                &p.death_reason, reason,
                                "Poisoned forensic death_reason must never be overwritten"
                            );
                        } else {
                            poisoned_reason = Some(p.death_reason.clone());
                        }
                    }
                    _ => {}
                }
            }

            // Clean Shutdown -> Terminated must always succeed and produce zero effects after.
            let shut = step(&mut lc, FsmEvent::Shutdown { reply_id: Some(99) });
            assert_eq!(
                shut,
                vec![FsmEffect::ShutdownWorkers { reply_id: Some(99) }]
            );
            step(&mut lc, FsmEvent::ShutdownComplete);
            assert_eq!(lc, EngineLifecycle::Terminated);
            assert!(step(&mut lc, FsmEvent::Pause).is_empty());
        }
    }
}

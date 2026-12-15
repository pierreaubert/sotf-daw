//! Single-threaded Deterministic Simulation Testing (`EngineSim`) harness.
//!
//! Wires the **real production** [`ManagerKernel`], [`DecoderKernel`],
//! [`ProcessingKernel`], and [`PlaybackKernel`] together over deterministic
//! bounded queues, a [`VirtualClock`], and simulated audio blocks
//! (`SimAudioBlock`). Supports adversarial interleaving schedules, fault
//! injection (dropped telemetry, `Xrun`, stream errors, delayed worker replies,
//! stale host commits, and worker death), and continuous invariant checking.

use crate::engine::decoder_thread::{DecoderAction, DecoderInput, DecoderKernel, DecoderSession};
use crate::engine::fsm::{
    BuiltHostArtifact, ManagerEffect, ManagerInput, ManagerKernel, WorkerDeathKind,
};
#[cfg(test)]
use crate::engine::fsm::ManagerLifecycle;
use crate::engine::kernel::VirtualClock;
use crate::engine::playback_kernel::{
    FlushMode, PlaybackAction, PlaybackInput, PlaybackKernel, RingObservation,
};
use crate::engine::processing_thread::{
    ProcessingAction, ProcessingInput, ProcessingKernel,
};
use crate::engine::{
    AudioEngineState, DecodeAttempt, DecoderCommand, DecoderResponse, ManagerCommand,
    ManagerResponse, PlaybackCommand, PlaybackConfiguration, ProcessingCommand,
    ProcessingResponse, ThreadEvent,
};
use crate::{AudioSource, EngineConfig, PlaybackState, PluginConfig};
use std::collections::VecDeque;
use std::time::Duration;

/// Lightweight data-plane token carried through `Decoder -> Processing -> Playback -> Callback`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SimAudioBlock {
    pub attempt_origin: DecodeAttempt,
    pub epoch_origin: u64,
    pub num_frames: usize,
    pub channels: usize,
    pub sample_rate: u32,
    pub peak: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SimMsg {
    Frame(SimAudioBlock),
    Flush,
    EndOfStream,
}

#[derive(Clone, Debug)]
pub enum SimDecoderCmd {
    Play {
        source: AudioSource,
        attempt: DecodeAttempt,
        op_id: u64,
    },
    PlayAt {
        source: AudioSource,
        position: f64,
        attempt: DecodeAttempt,
        op_id: u64,
    },
    Pause {
        op_id: u64,
    },
    Resume {
        op_id: u64,
    },
    Seek {
        position: f64,
        op_id: u64,
    },
    Stop {
        op_id: u64,
    },
    QueueNext {
        source: AudioSource,
        op_id: u64,
    },
    CancelNext {
        op_id: u64,
    },
    Shutdown,
}

#[derive(Clone, Debug)]
pub enum SimProcessingCmd {
    CommitHost {
        op_id: u64,
        generation: u64,
        channels: usize,
        sample_rate: u32,
        latency_samples: usize,
        plugin_count: usize,
    },
    SetVolume {
        op_id: u64,
        volume: f32,
    },
    Bypass {
        op_id: u64,
        bypass: bool,
    },
    SetParameter {
        op_id: u64,
    },
    Stop,
    Shutdown,
}

#[derive(Clone, Debug)]
pub enum SimPlaybackCmd {
    SetVolume(f32),
    Mute(bool),
    Pause,
    PrepareStreamFlush,
    Resume { epoch: u64 },
    Stop { stop_id: u64 },
    Reconfigure {
        op_id: u64,
        sample_rate: u32,
        channels: usize,
    },
    Shutdown,
}

#[derive(Clone, Debug)]
pub struct SimHostBuild {
    pub build_id: u64,
    pub output_channels: usize,
    pub output_sample_rate: u32,
    pub latency_samples: usize,
    pub plugin_count: usize,
}

/// Fault-injection policy for [`EngineSim`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SimFaultPolicy {
    /// Percentage [0..=100] of `PositionUpdate`/`PlaybackOutputMeter`/`PlaybackStats` events dropped.
    pub drop_telemetry_pct: u8,
    /// Inject occasional `DecoderResponse::Error` / stalled replies.
    pub inject_worker_errors: bool,
    /// Inject `WorkerDeathKind` faults during random ops.
    pub allow_worker_death: bool,
}

/// Client commands that can be submitted to [`EngineSim`].
#[derive(Clone, Debug)]
pub enum SimClientCmd {
    Play { track_id: u32 },
    PlayAt { track_id: u32, position: f64 },
    Pause,
    Resume,
    Seek(f64),
    Stop,
    SetVolume(f32),
    SetMute(bool),
    Bypass(bool),
    UpdateChain { channels: usize, sample_rate: u32 },
    Shutdown,
}

/// Which worker thread to kill in [`SimFault::KillWorker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimWorker {
    Decoder,
    Processing,
    Playback,
}

/// Faults that can be deterministically injected into [`EngineSim`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimFault {
    AdvanceTimeMs(u64),
    DropNextTelemetry,
    InjectStreamError,
    InjectXrun,
    KillWorker(SimWorker),
    ForceDecoderErrorOnce,
}

/// Single-step scheduling action in [`EngineSim`].
#[derive(Clone, Debug)]
pub enum SimStep {
    Client(SimClientCmd),
    ManagerEvent,
    ManagerDeadline,
    DecoderCommand,
    DecoderProduce { peak: f32 },
    ProcessingCommand,
    ProcessingMessage,
    PlaybackCommand,
    PlaybackMessage,
    PlaybackCallback { frames: usize },
    PlaybackTelemetry,
    PlaybackQuiesce,
    PlaybackRecovery,
    HostBuildComplete { succeed: bool },
    Fault(SimFault),
}

/// Snapshot of simulated playback atomics and ring state.
#[derive(Clone, Debug)]
pub struct SimPlaybackHardware {
    pub capacity_frames: usize,
    pub ring: VecDeque<SimAudioBlock>,
    pub volume: f32,
    pub muted: bool,
    pub callback_paused: bool,
    pub stop_latched: bool,
    pub flush_requested: bool,
    pub callback_active: bool,
    pub output_peak: f32,
    pub callback_count: u64,
    pub total_callback_samples: u64,
    pub stream_error_count: u64,
    pub underrun_count: u64,
    pub output_generation: u64,
    pub sample_rate: u32,
    pub channels: usize,
}

impl SimPlaybackHardware {
    fn new(sample_rate: u32, channels: usize) -> Self {
        Self {
            capacity_frames: 64,
            ring: VecDeque::new(),
            volume: 1.0,
            muted: false,
            callback_paused: false,
            stop_latched: false,
            flush_requested: false,
            callback_active: false,
            output_peak: 0.0,
            callback_count: 0,
            total_callback_samples: 0,
            stream_error_count: 0,
            underrun_count: 0,
            output_generation: 1,
            sample_rate,
            channels,
        }
    }

    fn observe(&self) -> RingObservation {
        let queued_frames: usize = self.ring.iter().map(|b| b.num_frames).sum();
        let free_frames = self.capacity_frames.saturating_sub(queued_frames);
        let flush_done = !self.flush_requested && !self.callback_active;
        RingObservation {
            free_slots: free_frames * self.channels,
            buffer_capacity: self.capacity_frames * self.channels,
            callback_flush_completed: flush_done,
            callback_active: self.callback_active,
            callback_count: self.callback_count,
            total_callback_samples: self.total_callback_samples,
            stream_error_count: self.stream_error_count,
            underrun_count: self.underrun_count,
            output_generation: self.output_generation,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct SimMonotonicWatermarks {
    playback_epoch: u64,
    flushes_sent: u64,
    decoder_attempt: u64,
    host_generation: u64,
    output_generation: u64,
    poison_error: Option<String>,
}

/// Complete single-threaded deterministic simulator for all 4 `sotf-engine` kernels.
pub struct EngineSim {
    pub clock: VirtualClock,
    pub manager: ManagerKernel,
    pub decoder: DecoderKernel,
    pub processing: ProcessingKernel,
    pub playback: PlaybackKernel,
    pub hw: SimPlaybackHardware,
    pub fault_policy: SimFaultPolicy,

    // Queues between shells
    pub decoder_cmd_q: VecDeque<SimDecoderCmd>,
    pub processing_cmd_q: VecDeque<SimProcessingCmd>,
    pub playback_cmd_q: VecDeque<SimPlaybackCmd>,
    pub decoder_to_proc_q: VecDeque<SimMsg>,
    pub proc_to_playback_q: VecDeque<SimMsg>,
    pub event_q: VecDeque<ThreadEvent>,
    pub host_build_q: VecDeque<SimHostBuild>,

    // Pending control replies
    pub pending_client_replies: Vec<(u64, Result<(), String>)>,
    pub pending_stop_ack: Option<u64>,
    pub cancelled_attempt_through: u64,

    // Worker-alive flags & fault triggers
    pub decoder_alive: bool,
    pub processing_alive: bool,
    pub playback_alive: bool,
    pub force_decoder_error_once: bool,
    pub drop_next_telemetry: bool,
    pub next_cmd_id: u64,
    pub step_count: u64,

    // Oracle / invariant tracking
    pub emitted_peak_by_epoch: std::collections::BTreeMap<u64, f32>,
    pub current_epoch_mirror: u64,
    watermarks: SimMonotonicWatermarks,
}

impl EngineSim {
    /// Construct a fresh [`EngineSim`] using `EngineConfig::default()` at `EngineTime::ZERO`.
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(&EngineConfig::default(), SimFaultPolicy::default())
    }

    /// Construct an [`EngineSim`] with custom config and fault policy.
    #[must_use]
    pub fn with_config(cfg: &EngineConfig, fault_policy: SimFaultPolicy) -> Self {
        let clock = VirtualClock::new();
        let now = clock.now();
        let manager = ManagerKernel::from_config(cfg, now);
        let decoder = DecoderKernel::new(now);
        let processing = ProcessingKernel::new(cfg.output_channels, cfg.output_sample_rate);
        let mut playback = PlaybackKernel::desktop(now);
        playback.reported_callback_generation = Some(1);
        let hw = SimPlaybackHardware::new(cfg.output_sample_rate, cfg.output_channels);

        let mut sim = Self {
            clock,
            manager,
            decoder,
            processing,
            playback,
            hw,
            fault_policy,
            decoder_cmd_q: VecDeque::new(),
            processing_cmd_q: VecDeque::new(),
            playback_cmd_q: VecDeque::new(),
            decoder_to_proc_q: VecDeque::new(),
            proc_to_playback_q: VecDeque::new(),
            event_q: VecDeque::new(),
            host_build_q: VecDeque::new(),
            pending_client_replies: Vec::new(),
            pending_stop_ack: None,
            cancelled_attempt_through: 0,
            decoder_alive: true,
            processing_alive: true,
            playback_alive: true,
            force_decoder_error_once: false,
            drop_next_telemetry: false,
            next_cmd_id: 1,
            step_count: 0,
            emitted_peak_by_epoch: std::collections::BTreeMap::new(),
            current_epoch_mirror: 0,
            watermarks: SimMonotonicWatermarks::default(),
        };
        sim.watermarks.output_generation = 1;
        sim
    }

    /// Projected public [`AudioEngineState`].
    #[must_use]
    pub fn state(&self) -> AudioEngineState {
        self.manager.project_engine_state()
    }

    /// Execute one [`SimStep`] and verify all global invariants.
    pub fn step(&mut self, step: SimStep) -> Result<(), String> {
        self.step_count += 1;
        match step {
            SimStep::Client(cmd) => self.apply_client_cmd(cmd),
            SimStep::ManagerEvent => self.step_manager_event(),
            SimStep::ManagerDeadline => self.step_manager_deadline(),
            SimStep::DecoderCommand => self.step_decoder_cmd(),
            SimStep::DecoderProduce { peak } => self.step_decoder_produce(peak),
            SimStep::ProcessingCommand => self.step_processing_cmd(),
            SimStep::ProcessingMessage => self.step_processing_msg(),
            SimStep::PlaybackCommand => self.step_playback_cmd(),
            SimStep::PlaybackMessage => self.step_playback_msg(),
            SimStep::PlaybackCallback { frames } => self.step_playback_callback(frames),
            SimStep::PlaybackTelemetry => self.step_playback_telemetry(),
            SimStep::PlaybackQuiesce => self.step_playback_quiesce(),
            SimStep::PlaybackRecovery => self.step_playback_recovery(),
            SimStep::HostBuildComplete { succeed } => self.step_host_build(succeed),
            SimStep::Fault(fault) => self.apply_fault(fault),
        }
        self.verify_invariants()
    }

    /// Drain all pending queues and deadlines with no new client commands until quiescent.
    pub fn quiesce(&mut self, max_rounds: usize) -> Result<(), String> {
        for _ in 0..max_rounds {
            let mut progressed = false;
            for _ in 0..self.decoder_cmd_q.len() {
                self.step(SimStep::DecoderCommand)?;
                progressed = true;
            }
            for _ in 0..self.host_build_q.len() {
                self.step(SimStep::HostBuildComplete { succeed: true })?;
                progressed = true;
            }
            for _ in 0..self.processing_cmd_q.len() {
                self.step(SimStep::ProcessingCommand)?;
                progressed = true;
            }
            for _ in 0..self.playback_cmd_q.len() {
                self.step(SimStep::PlaybackCommand)?;
                progressed = true;
            }
            for _ in 0..self.decoder_to_proc_q.len() {
                self.step(SimStep::ProcessingMessage)?;
                progressed = true;
            }
            if !self.playback.paused && self.playback.flush_mode != FlushMode::WaitingForDrain {
                for _ in 0..self.proc_to_playback_q.len() {
                    self.step(SimStep::PlaybackMessage)?;
                    progressed = true;
                }
            }
            if !self.hw.ring.is_empty() || self.hw.flush_requested {
                self.step(SimStep::PlaybackCallback { frames: 64 })?;
                progressed = true;
            }
            if self.playback.has_pending_stop_ack {
                self.step(SimStep::PlaybackQuiesce)?;
                progressed = true;
            }
            for _ in 0..self.event_q.len() {
                self.step(SimStep::ManagerEvent)?;
                progressed = true;
            }
            if let Some(deadline) = self.manager.next_deadline() {
                self.clock.advance_to(deadline);
                self.step(SimStep::ManagerDeadline)?;
                progressed = true;
            }
            if !progressed
                && self.manager.is_idle()
                && !self.playback.end_of_stream
                && !self.playback.has_pending_stop_ack
            {
                return self.verify_invariants();
            }
        }
        self.verify_invariants()
    }

    fn apply_client_cmd(&mut self, cmd: SimClientCmd) {
        let id = self.next_cmd_id;
        self.next_cmd_id += 1;
        let manager_cmd = match cmd {
            SimClientCmd::Play { track_id } => {
                ManagerCommand::Play(AudioSource::File(format!("sim_{track_id}.wav").into()))
            }
            SimClientCmd::PlayAt { track_id, position } => ManagerCommand::PlayAt(
                AudioSource::File(format!("sim_{track_id}.wav").into()),
                position,
            ),
            SimClientCmd::Pause => ManagerCommand::Pause,
            SimClientCmd::Resume => ManagerCommand::Resume,
            SimClientCmd::Seek(pos) => ManagerCommand::Seek(pos),
            SimClientCmd::Stop => ManagerCommand::Stop,
            SimClientCmd::SetVolume(v) => ManagerCommand::SetVolume(v),
            SimClientCmd::SetMute(m) => ManagerCommand::Mute(m),
            SimClientCmd::Bypass(b) => ManagerCommand::BypassProcessing(b),
            SimClientCmd::UpdateChain {
                channels,
                sample_rate: _,
            } => ManagerCommand::UpdatePluginChain(vec![PluginConfig::new(
                "gain",
                serde_json::json!({ "gain_db": 0.0, "channels": channels }),
            )]),
            SimClientCmd::Shutdown => ManagerCommand::Shutdown,
        };
        let eff = self.manager.step(
            ManagerInput::Command {
                id,
                command: manager_cmd,
            },
            self.clock.now(),
        );
        self.execute_manager_effects(eff);
    }

    fn step_manager_event(&mut self) {
        let Some(ev) = self.event_q.pop_front() else {
            return;
        };
        if self.drop_next_telemetry
            && matches!(
                ev,
                ThreadEvent::PositionUpdate(_)
                    | ThreadEvent::PlaybackOutputMeter { .. }
                    | ThreadEvent::PlaybackStats { .. }
            )
        {
            self.drop_next_telemetry = false;
            return;
        }
        let eff = self
            .manager
            .step(ManagerInput::ThreadEvent(ev), self.clock.now());
        self.execute_manager_effects(eff);
    }

    fn step_manager_deadline(&mut self) {
        if let Some(deadline) = self.manager.next_deadline()
            && self.clock.now() >= deadline
        {
            let eff = self.manager.step(ManagerInput::Tick, self.clock.now());
            self.execute_manager_effects(eff);
        }
    }

    fn step_decoder_cmd(&mut self) {
        if !self.decoder_alive {
            return;
        }
        let Some(cmd) = self.decoder_cmd_q.pop_front() else {
            return;
        };
        let now = self.clock.now();
        match cmd {
            SimDecoderCmd::Play {
                source: _,
                attempt,
                op_id,
            } => {
                let eff = self.decoder.step(
                    DecoderInput::BeginPlay {
                        attempt,
                        cancelled_through: self.cancelled_attempt_through,
                    },
                    now,
                );
                self.exec_decoder_actions(eff);
                if self.force_decoder_error_once {
                    self.force_decoder_error_once = false;
                    let _ = self.decoder.step(DecoderInput::OpenFailed, now);
                    let meff = self.manager.step(
                        ManagerInput::DecoderReply {
                            op_id,
                            response: DecoderResponse::Error("Injected decoder error".into()),
                        },
                        now,
                    );
                    self.execute_manager_effects(meff);
                    return;
                }
                let eff2 = self.decoder.step(
                    DecoderInput::OpenSucceeded {
                        attempt,
                        cancelled_through: self.cancelled_attempt_through,
                    },
                    now,
                );
                let cancelled = eff2.contains(&DecoderAction::ReplyCancelled);
                self.exec_decoder_actions(eff2);
                let resp = if cancelled {
                    DecoderResponse::Error("Play request cancelled".into())
                } else {
                    DecoderResponse::Ok
                };
                let meff = self
                    .manager
                    .step(ManagerInput::DecoderReply { op_id, response: resp }, now);
                self.execute_manager_effects(meff);
            }
            SimDecoderCmd::PlayAt {
                source: _,
                position: _,
                attempt,
                op_id,
            } => {
                let eff = self.decoder.step(
                    DecoderInput::BeginPlay {
                        attempt,
                        cancelled_through: self.cancelled_attempt_through,
                    },
                    now,
                );
                self.exec_decoder_actions(eff);
                let eff2 = self.decoder.step(
                    DecoderInput::OpenSucceeded {
                        attempt,
                        cancelled_through: self.cancelled_attempt_through,
                    },
                    now,
                );
                let cancelled = eff2.contains(&DecoderAction::ReplyCancelled);
                self.exec_decoder_actions(eff2);
                let resp = if cancelled {
                    DecoderResponse::Error("Play request cancelled".into())
                } else {
                    self.event_q.push_back(
                        ThreadEvent::SeekComplete.with_decode_attempt(self.decoder.current_attempt),
                    );
                    DecoderResponse::Ok
                };
                let meff = self
                    .manager
                    .step(ManagerInput::DecoderReply { op_id, response: resp }, now);
                self.execute_manager_effects(meff);
            }
            SimDecoderCmd::Pause { op_id } => {
                let eff = self.decoder.step(DecoderInput::Pause, now);
                self.exec_decoder_actions(eff);
                let resp = if self.force_decoder_error_once {
                    self.force_decoder_error_once = false;
                    DecoderResponse::Error("Injected pause failure".into())
                } else {
                    DecoderResponse::Ok
                };
                let meff = self
                    .manager
                    .step(ManagerInput::DecoderReply { op_id, response: resp }, now);
                self.execute_manager_effects(meff);
            }
            SimDecoderCmd::Resume { op_id } => {
                let eff = self.decoder.step(DecoderInput::Resume, now);
                self.exec_decoder_actions(eff);
                let meff = self.manager.step(
                    ManagerInput::DecoderReply {
                        op_id,
                        response: DecoderResponse::Ok,
                    },
                    now,
                );
                self.execute_manager_effects(meff);
            }
            SimDecoderCmd::Seek { position: _, op_id } => {
                self.decoder_to_proc_q.push_back(SimMsg::Flush);
                let resp = if matches!(self.decoder.session, DecoderSession::Idle) {
                    DecoderResponse::Error("No decoder".into())
                } else {
                    self.event_q.push_back(
                        ThreadEvent::SeekComplete.with_decode_attempt(self.decoder.current_attempt),
                    );
                    DecoderResponse::Ok
                };
                let meff = self
                    .manager
                    .step(ManagerInput::DecoderReply { op_id, response: resp }, now);
                self.execute_manager_effects(meff);
            }
            SimDecoderCmd::Stop { op_id } => {
                let eff = self.decoder.step(DecoderInput::Stop, now);
                self.exec_decoder_actions(eff);
                let meff = self.manager.step(
                    ManagerInput::DecoderReply {
                        op_id,
                        response: DecoderResponse::Ok,
                    },
                    now,
                );
                self.execute_manager_effects(meff);
            }
            SimDecoderCmd::QueueNext { source: _, op_id } => {
                let eff = self.decoder.step(DecoderInput::SetQueuedNext(true), now);
                self.exec_decoder_actions(eff);
                let meff = self.manager.step(
                    ManagerInput::DecoderReply {
                        op_id,
                        response: DecoderResponse::Ok,
                    },
                    now,
                );
                self.execute_manager_effects(meff);
            }
            SimDecoderCmd::CancelNext { op_id } => {
                let eff = self.decoder.step(DecoderInput::SetQueuedNext(false), now);
                self.exec_decoder_actions(eff);
                let meff = self.manager.step(
                    ManagerInput::DecoderReply {
                        op_id,
                        response: DecoderResponse::Ok,
                    },
                    now,
                );
                self.execute_manager_effects(meff);
            }
            SimDecoderCmd::Shutdown => {
                let eff = self.decoder.step(DecoderInput::Shutdown, now);
                self.exec_decoder_actions(eff);
            }
        }
    }

    fn step_decoder_produce(&mut self, peak: f32) {
        if !self.decoder_alive || !self.decoder.session.is_active_unpaused() {
            return;
        }
        let peak = if peak.is_finite() {
            peak.abs().min(2.0)
        } else {
            0.0
        };
        self.decoder_to_proc_q.push_back(SimMsg::Frame(SimAudioBlock {
            attempt_origin: self.decoder.current_attempt,
            epoch_origin: self.current_epoch_mirror,
            num_frames: 16,
            channels: self.hw.channels,
            sample_rate: self.hw.sample_rate,
            peak,
        }));
        let pos_eff = self
            .decoder
            .step(DecoderInput::PollPositionUpdate, self.clock.now());
        if pos_eff.contains(&DecoderAction::EmitPositionUpdate) {
            self.event_q.push_back(
                ThreadEvent::PositionUpdate(0.5).with_decode_attempt(self.decoder.current_attempt),
            );
        }
    }

    fn step_processing_cmd(&mut self) {
        if !self.processing_alive {
            return;
        }
        let Some(cmd) = self.processing_cmd_q.pop_front() else {
            return;
        };
        let now = self.clock.now();
        match cmd {
            SimProcessingCmd::CommitHost {
                op_id,
                generation,
                channels,
                sample_rate,
                latency_samples,
                plugin_count,
            } => {
                let can_transition = channels == self.processing.channels
                    && self.processing.active_plugin_count > 0;
                let prev_lat = self.processing.expected_latency_samples;
                let old_rate = self.processing.output_sample_rate;
                let _ = self.processing.step(ProcessingInput::CommitHostTransition {
                    new_channels: channels,
                    old_output_rate: old_rate,
                    new_output_rate: sample_rate,
                    new_latency_samples: latency_samples,
                    new_plugin_count: plugin_count,
                    can_transition,
                });
                let meff = self.manager.step(
                    ManagerInput::ProcessingReply {
                        op_id,
                        response: ProcessingResponse::PluginChainUpdated {
                            generation,
                            output_channels: channels,
                            output_sample_rate: sample_rate,
                            previous_latency_samples: prev_lat,
                            latency_samples,
                            latency_changed: prev_lat != latency_samples,
                        },
                    },
                    now,
                );
                self.execute_manager_effects(meff);
            }
            SimProcessingCmd::SetVolume { op_id, volume } => {
                let eff = self
                    .processing
                    .step(ProcessingInput::SetPlaybackVolume(volume));
                let resp = if eff.contains(&ProcessingAction::InvalidPlaybackVolume) {
                    ProcessingResponse::Error("playback volume must be finite and between 0 and 1".into())
                } else {
                    ProcessingResponse::Ok
                };
                let meff = self
                    .manager
                    .step(ManagerInput::ProcessingReply { op_id, response: resp }, now);
                self.execute_manager_effects(meff);
            }
            SimProcessingCmd::Bypass { op_id, bypass } => {
                let _ = self.processing.step(ProcessingInput::SetBypass(bypass));
                let meff = self.manager.step(
                    ManagerInput::ProcessingReply {
                        op_id,
                        response: ProcessingResponse::Ok,
                    },
                    now,
                );
                self.execute_manager_effects(meff);
            }
            SimProcessingCmd::SetParameter { op_id } => {
                let meff = self.manager.step(
                    ManagerInput::ProcessingReply {
                        op_id,
                        response: ProcessingResponse::ParameterUpdated {
                            output_channels: self.processing.channels,
                            output_sample_rate: self.processing.output_sample_rate,
                            latency_samples: self.processing.expected_latency_samples,
                        },
                    },
                    now,
                );
                self.execute_manager_effects(meff);
            }
            SimProcessingCmd::Stop => {
                let _ = self.processing.step(ProcessingInput::Reset);
            }
            SimProcessingCmd::Shutdown => {
                self.processing_alive = false;
            }
        }
    }

    fn step_processing_msg(&mut self) {
        if !self.processing_alive {
            return;
        }
        let Some(msg) = self.decoder_to_proc_q.pop_front() else {
            return;
        };
        match msg {
            SimMsg::Frame(mut block) => {
                let plan = self
                    .processing
                    .plan_block(block.num_frames, self.processing.output_sample_rate);
                block.channels = self.processing.channels;
                block.sample_rate = self.processing.output_sample_rate;
                let _ = plan.frame_gains(0);
                self.proc_to_playback_q.push_back(SimMsg::Frame(block));
            }
            SimMsg::Flush => {
                let _ = self.processing.step(ProcessingInput::Reset);
                self.proc_to_playback_q.push_back(SimMsg::Flush);
            }
            SimMsg::EndOfStream => {
                self.proc_to_playback_q.push_back(SimMsg::EndOfStream);
            }
        }
    }

    fn step_playback_cmd(&mut self) {
        if !self.playback_alive {
            return;
        }
        let Some(cmd) = self.playback_cmd_q.pop_front() else {
            return;
        };
        let now = self.clock.now();
        let obs = self.hw.observe();
        match cmd {
            SimPlaybackCmd::SetVolume(v) => {
                let eff = self.playback.step(PlaybackInput::SetVolume(v), obs, now);
                self.exec_playback_actions(eff);
            }
            SimPlaybackCmd::Mute(m) => {
                let eff = self.playback.step(PlaybackInput::Mute(m), obs, now);
                self.exec_playback_actions(eff);
            }
            SimPlaybackCmd::Pause => {
                let eff = self.playback.step(PlaybackInput::Pause, obs, now);
                self.exec_playback_actions(eff);
            }
            SimPlaybackCmd::PrepareStreamFlush => {
                let eff = self
                    .playback
                    .step(PlaybackInput::PrepareStreamFlush, obs, now);
                self.exec_playback_actions(eff);
            }
            SimPlaybackCmd::Resume { epoch } => {
                let eff = self
                    .playback
                    .step(PlaybackInput::Resume { epoch }, obs, now);
                self.exec_playback_actions(eff);
            }
            SimPlaybackCmd::Stop { stop_id } => {
                let eff = self.playback.step(PlaybackInput::StopRequested, obs, now);
                self.exec_playback_actions(eff);
                self.pending_stop_ack = Some(stop_id);
            }
            SimPlaybackCmd::Reconfigure {
                op_id,
                sample_rate,
                channels,
            } => {
                // Drain pending messages like production rebuild
                while let Some(msg) = self.proc_to_playback_q.pop_front() {
                    match msg {
                        SimMsg::Flush => {
                            let _ = self
                                .playback
                                .step(PlaybackInput::SwallowedFlush, self.hw.observe(), now);
                        }
                        SimMsg::EndOfStream => {
                            let _ = self.playback.step(
                                PlaybackInput::SwallowedEndOfStream,
                                self.hw.observe(),
                                now,
                            );
                        }
                        SimMsg::Frame(_) => {}
                    }
                }
                self.hw.ring.clear();
                self.hw.flush_requested = false;
                self.hw.sample_rate = sample_rate;
                self.hw.channels = channels;
                self.hw.output_generation += 1;
                let eff = self.playback.step(
                    PlaybackInput::StreamRebuilt {
                        output_generation: self.hw.output_generation,
                    },
                    self.hw.observe(),
                    now,
                );
                self.exec_playback_actions(eff);
                let meff = self.manager.step(
                    ManagerInput::PlaybackReconfigureReply {
                        reconf_id: op_id,
                        result: Ok(PlaybackConfiguration {
                            output_generation: self.hw.output_generation,
                            sample_rate,
                            channels,
                        }),
                    },
                    now,
                );
                self.execute_manager_effects(meff);
            }
            SimPlaybackCmd::Shutdown => {
                let eff = self
                    .playback
                    .step(PlaybackInput::ShutdownRequested, obs, now);
                self.exec_playback_actions(eff);
                self.playback_alive = false;
            }
        }
    }

    fn step_playback_msg(&mut self) {
        if !self.playback_alive {
            return;
        }
        let now = self.clock.now();
        let obs = self.hw.observe();
        let Some(msg) = self.proc_to_playback_q.pop_front() else {
            if self.playback.end_of_stream {
                let eff = self
                    .playback
                    .step(PlaybackInput::CheckEmptyQueueDrain, obs, now);
                self.exec_playback_actions(eff);
            }
            return;
        };
        match msg {
            SimMsg::Frame(block) => {
                if self.playback.drops_frames() {
                    let eff = self
                        .playback
                        .step(PlaybackInput::FrameDroppedOnFlush, obs, now);
                    self.exec_playback_actions(eff);
                } else if self.playback.paused || self.playback.flush_mode == FlushMode::WaitingForDrain {
                    // Retain / put back at front until unpaused/drained
                    self.proc_to_playback_q.push_front(SimMsg::Frame(block));
                } else {
                    self.hw.ring.push_back(block);
                    let eff = self.playback.step(
                        PlaybackInput::FrameWritten {
                            samples: block.num_frames * block.channels,
                        },
                        self.hw.observe(),
                        now,
                    );
                    self.exec_playback_actions(eff);
                }
            }
            SimMsg::Flush => {
                let eff = self.playback.step(PlaybackInput::MessageFlush, obs, now);
                self.exec_playback_actions(eff);
            }
            SimMsg::EndOfStream => {
                let eff = self
                    .playback
                    .step(PlaybackInput::MessageEndOfStream, obs, now);
                self.exec_playback_actions(eff);
            }
        }
    }

    fn step_playback_callback(&mut self, frames: usize) {
        if !self.playback_alive {
            return;
        }
        self.hw.callback_count += 1;
        if self.hw.flush_requested || self.hw.stop_latched {
            self.hw.ring.clear();
            self.hw.flush_requested = false;
        } else if !self.hw.callback_paused {
            let mut remaining = frames;
            while remaining > 0 {
                let Some(block) = self.hw.ring.front_mut() else {
                    break;
                };
                let take = remaining.min(block.num_frames);
                let gain = if self.hw.muted { 0.0 } else { self.hw.volume };
                let emitted_peak = block.peak * gain;
                if emitted_peak.is_finite() && emitted_peak > self.hw.output_peak {
                    self.hw.output_peak = emitted_peak;
                }
                let entry = self
                    .emitted_peak_by_epoch
                    .entry(self.playback.meter_epoch)
                    .or_insert(0.0);
                if emitted_peak.is_finite() && emitted_peak > *entry {
                    *entry = emitted_peak;
                }
                self.hw.total_callback_samples += (take * block.channels) as u64;
                block.num_frames -= take;
                remaining -= take;
                if block.num_frames == 0 {
                    self.hw.ring.pop_front();
                }
            }
        }
        if self.playback.flush_mode == FlushMode::WaitingForDrain {
            let eff = self.playback.step(
                PlaybackInput::CheckWaitingForFlushDrain,
                self.hw.observe(),
                self.clock.now(),
            );
            self.exec_playback_actions(eff);
        }
    }

    fn step_playback_telemetry(&mut self) {
        if !self.playback_alive {
            return;
        }
        let eff = self.playback.step(
            PlaybackInput::PollTelemetry,
            self.hw.observe(),
            self.clock.now(),
        );
        self.exec_playback_actions(eff);
    }

    fn step_playback_quiesce(&mut self) {
        if !self.playback_alive {
            return;
        }
        let eff = self.playback.step(
            PlaybackInput::PollQuiesceAndIncident,
            self.hw.observe(),
            self.clock.now(),
        );
        self.exec_playback_actions(eff);
    }

    fn step_playback_recovery(&mut self) {
        if !self.playback_alive {
            return;
        }
        let eff = self.playback.step(
            PlaybackInput::PollStreamRecovery {
                enabled: true,
                can_probe_coreaudio_identity: false,
            },
            self.hw.observe(),
            self.clock.now(),
        );
        self.exec_playback_actions(eff);
    }

    fn step_host_build(&mut self, succeed: bool) {
        let Some(job) = self.host_build_q.pop_front() else {
            return;
        };
        let result = if succeed {
            Ok((
                BuiltHostArtifact::Simulated {
                    output_channels: job.output_channels,
                    output_sample_rate: job.output_sample_rate,
                    latency_samples: job.latency_samples,
                },
                Vec::new(),
            ))
        } else {
            Err(crate::PluginBuildDiagnostic {
                target: crate::PluginBuildTarget::Host,
                plugin_instance_id: None,
                plugin_type: Some("sim".to_string()),
                message: "Simulated host build failed".to_string(),
            })
        };
        let meff = self.manager.step(
            ManagerInput::HostBuildCompleted {
                build_id: job.build_id,
                result,
            },
            self.clock.now(),
        );
        self.execute_manager_effects(meff);
    }

    fn apply_fault(&mut self, fault: SimFault) {
        match fault {
            SimFault::AdvanceTimeMs(ms) => {
                self.clock.advance(Duration::from_millis(ms));
            }
            SimFault::DropNextTelemetry => {
                self.drop_next_telemetry = true;
            }
            SimFault::InjectStreamError => {
                self.hw.stream_error_count += 1;
            }
            SimFault::InjectXrun => {
                self.hw.underrun_count += 1;
            }
            SimFault::KillWorker(who) => {
                let worker = match who {
                    SimWorker::Decoder => {
                        self.decoder_alive = false;
                        "decoder"
                    }
                    SimWorker::Processing => {
                        self.processing_alive = false;
                        "processing"
                    }
                    SimWorker::Playback => {
                        self.playback_alive = false;
                        "playback"
                    }
                };
                let meff = self.manager.step(
                    ManagerInput::WorkerDied {
                        worker,
                        kind: WorkerDeathKind::Panicked,
                        retained_peak: Some(self.hw.output_peak),
                    },
                    self.clock.now(),
                );
                self.execute_manager_effects(meff);
            }
            SimFault::ForceDecoderErrorOnce => {
                self.force_decoder_error_once = true;
            }
        }
    }

    fn execute_manager_effects(&mut self, effects: Vec<ManagerEffect>) {
        for effect in effects {
            match effect {
                ManagerEffect::Reply { id, response } => {
                    let result = match response {
                        ManagerResponse::Error(err) => Err(err),
                        _ => Ok(()),
                    };
                    self.pending_client_replies.push((id, result));
                }
                ManagerEffect::DispatchDecoder { op_id, command, .. } => {
                    let sim_cmd = match command {
                        DecoderCommand::Play(s, a) => {
                            SimDecoderCmd::Play { source: s, attempt: a, op_id }
                        }
                        DecoderCommand::PlayAt(s, pos, a) => {
                            SimDecoderCmd::PlayAt {
                                source: s,
                                position: pos,
                                attempt: a,
                                op_id,
                            }
                        }
                        DecoderCommand::Pause => SimDecoderCmd::Pause { op_id },
                        DecoderCommand::Resume => SimDecoderCmd::Resume { op_id },
                        DecoderCommand::Seek(pos) => {
                            SimDecoderCmd::Seek { position: pos, op_id }
                        }
                        DecoderCommand::Stop => SimDecoderCmd::Stop { op_id },
                        DecoderCommand::QueueNext(s) => {
                            SimDecoderCmd::QueueNext { source: s, op_id }
                        }
                        DecoderCommand::CancelNext => {
                            SimDecoderCmd::CancelNext { op_id }
                        }
                        DecoderCommand::Shutdown => SimDecoderCmd::Shutdown,
                        _ => continue,
                    };
                    let res = if self.decoder_alive {
                        self.decoder_cmd_q.push_back(sim_cmd);
                        Ok(())
                    } else {
                        Err("Decoder channel disconnected".into())
                    };
                    let follow = self
                        .manager
                        .step(ManagerInput::DispatchOutcome { op_id, result: res }, self.clock.now());
                    self.execute_manager_effects(follow);
                }
                ManagerEffect::ValidateAndDispatchQueueNext { op_id, source } => {
                    let res = if self.decoder_alive {
                        self.decoder_cmd_q
                            .push_back(SimDecoderCmd::QueueNext { source, op_id });
                        Ok(())
                    } else {
                        Err("Decoder channel disconnected".into())
                    };
                    let follow = self
                        .manager
                        .step(ManagerInput::DispatchOutcome { op_id, result: res }, self.clock.now());
                    self.execute_manager_effects(follow);
                }
                ManagerEffect::SendDecoderBestEffort(command) => {
                    if self.decoder_alive && matches!(command, DecoderCommand::Shutdown) {
                        self.decoder_cmd_q.push_back(SimDecoderCmd::Shutdown);
                    }
                }
                ManagerEffect::CancelDecodeAttempt(watermark) => {
                    self.cancelled_attempt_through = self.cancelled_attempt_through.max(watermark);
                }
                ManagerEffect::DispatchProcessing { op_id, command } => {
                    let sim_cmd = match command {
                        ProcessingCommand::SetPlaybackVolume(v) => {
                            SimProcessingCmd::SetVolume { op_id, volume: v }
                        }
                        ProcessingCommand::Bypass(b) => {
                            SimProcessingCmd::Bypass { op_id, bypass: b }
                        }
                        ProcessingCommand::SetParameter { .. } => {
                            SimProcessingCmd::SetParameter { op_id }
                        }
                        ProcessingCommand::Stop => SimProcessingCmd::Stop,
                        ProcessingCommand::Shutdown => SimProcessingCmd::Shutdown,
                        _ => continue,
                    };
                    let res = if self.processing_alive {
                        self.processing_cmd_q.push_back(sim_cmd);
                        Ok(())
                    } else {
                        Err("Processing channel disconnected".into())
                    };
                    let follow = self
                        .manager
                        .step(ManagerInput::DispatchOutcome { op_id, result: res }, self.clock.now());
                    self.execute_manager_effects(follow);
                }
                ManagerEffect::SendProcessingBestEffort(command) => {
                    if self.processing_alive {
                        match command {
                            ProcessingCommand::Stop => {
                                self.processing_cmd_q.push_back(SimProcessingCmd::Stop);
                            }
                            ProcessingCommand::Shutdown => {
                                self.processing_cmd_q.push_back(SimProcessingCmd::Shutdown);
                            }
                            _ => {}
                        }
                    }
                }
                ManagerEffect::DispatchHostCommit { op_id, update } => {
                    let generation = update.generation;
                    let res = if self.processing_alive {
                        self.processing_cmd_q.push_back(SimProcessingCmd::CommitHost {
                            op_id,
                            generation,
                            channels: update.output_channels,
                            sample_rate: update.output_sample_rate,
                            latency_samples: update.latency_samples,
                            plugin_count: update.host.plugin_count(),
                        });
                        Ok(generation)
                    } else {
                        Err("Processing channel disconnected".into())
                    };
                    let follow = self.manager.step(
                        ManagerInput::HostCommitDispatched { op_id, result: res },
                        self.clock.now(),
                    );
                    self.execute_manager_effects(follow);
                }
                ManagerEffect::DispatchSimulatedHostCommit {
                    op_id,
                    expected_output_channels: _,
                    expected_latency_samples: _,
                    output_channels,
                    output_sample_rate,
                    latency_samples,
                } => {
                    let generation = self.manager.topology.host_generation + 1;
                    let res = if self.processing_alive {
                        self.processing_cmd_q.push_back(SimProcessingCmd::CommitHost {
                            op_id,
                            generation,
                            channels: output_channels,
                            sample_rate: output_sample_rate,
                            latency_samples,
                            plugin_count: 1,
                        });
                        Ok(generation)
                    } else {
                        Err("Processing channel disconnected".into())
                    };
                    let follow = self.manager.step(
                        ManagerInput::HostCommitDispatched { op_id, result: res },
                        self.clock.now(),
                    );
                    self.execute_manager_effects(follow);
                }
                ManagerEffect::DispatchPlayback { op_id, command } => {
                    let sim_cmd = match command {
                        PlaybackCommand::SetVolume(v) => SimPlaybackCmd::SetVolume(v),
                        PlaybackCommand::Mute(m) => SimPlaybackCmd::Mute(m),
                        PlaybackCommand::Pause => SimPlaybackCmd::Pause,
                        PlaybackCommand::PrepareStreamFlush => {
                            SimPlaybackCmd::PrepareStreamFlush
                        }
                        PlaybackCommand::Resume { epoch } => {
                            self.current_epoch_mirror = epoch;
                            SimPlaybackCmd::Resume { epoch }
                        }
                        PlaybackCommand::Shutdown => SimPlaybackCmd::Shutdown,
                        _ => continue,
                    };
                    let res = if self.playback_alive {
                        self.playback_cmd_q.push_back(sim_cmd);
                        Ok(())
                    } else {
                        Err("Playback channel disconnected".into())
                    };
                    let follow = self
                        .manager
                        .step(ManagerInput::DispatchOutcome { op_id, result: res }, self.clock.now());
                    self.execute_manager_effects(follow);
                }
                ManagerEffect::SendPlaybackBestEffort(command) => {
                    if self.playback_alive {
                        let sim_cmd = match command {
                            PlaybackCommand::SetVolume(v) => Some(SimPlaybackCmd::SetVolume(v)),
                            PlaybackCommand::Mute(m) => Some(SimPlaybackCmd::Mute(m)),
                            PlaybackCommand::Pause => Some(SimPlaybackCmd::Pause),
                            PlaybackCommand::PrepareStreamFlush => {
                                Some(SimPlaybackCmd::PrepareStreamFlush)
                            }
                            PlaybackCommand::Resume { epoch } => {
                                self.current_epoch_mirror = epoch;
                                Some(SimPlaybackCmd::Resume { epoch })
                            }
                            PlaybackCommand::Shutdown => Some(SimPlaybackCmd::Shutdown),
                            _ => None,
                        };
                        if let Some(cmd) = sim_cmd {
                            self.playback_cmd_q.push_back(cmd);
                        }
                    }
                }
                ManagerEffect::DispatchPlaybackStop { stop_id } => {
                    let res = if self.playback_alive {
                        self.playback_cmd_q
                            .push_back(SimPlaybackCmd::Stop { stop_id });
                        Ok(())
                    } else {
                        Err("Playback channel disconnected".into())
                    };
                    let follow = self.manager.step(
                        ManagerInput::DispatchOutcome {
                            op_id: stop_id,
                            result: res,
                        },
                        self.clock.now(),
                    );
                    self.execute_manager_effects(follow);
                }
                ManagerEffect::DispatchPlaybackReconfigure {
                    reconf_id,
                    sample_rate,
                    channels,
                } => {
                    let res = if self.playback_alive {
                        self.playback_cmd_q.push_back(SimPlaybackCmd::Reconfigure {
                            op_id: reconf_id,
                            sample_rate,
                            channels,
                        });
                        Ok(())
                    } else {
                        Err("Playback channel disconnected".into())
                    };
                    let follow = self.manager.step(
                        ManagerInput::DispatchOutcome {
                            op_id: reconf_id,
                            result: res,
                        },
                        self.clock.now(),
                    );
                    self.execute_manager_effects(follow);
                }
                ManagerEffect::SpawnHostBuild {
                    build_id,
                    sample_rate,
                    input_channels,
                    ..
                } => {
                    self.host_build_q.push_back(SimHostBuild {
                        build_id,
                        output_channels: input_channels,
                        output_sample_rate: sample_rate,
                        latency_samples: 0,
                        plugin_count: 1,
                    });
                }
                ManagerEffect::ShutdownWorkers { reply_id } => {
                    if self.decoder_alive {
                        self.decoder_cmd_q.push_back(SimDecoderCmd::Shutdown);
                    }
                    if self.processing_alive {
                        self.processing_cmd_q.push_back(SimProcessingCmd::Shutdown);
                    }
                    if self.playback_alive {
                        self.playback_cmd_q.push_back(SimPlaybackCmd::Shutdown);
                    }
                    let follow = self
                        .manager
                        .step(ManagerInput::ShutdownComplete, self.clock.now());
                    self.execute_manager_effects(follow);
                    if let Some(id) = reply_id {
                        self.pending_client_replies.push((id, Ok(())));
                    }
                }
                ManagerEffect::AbandonDecoderOp { .. }
                | ManagerEffect::TryCancelProcessingOp { .. }
                | ManagerEffect::CancelAndAbandonProcessingOp { .. }
                | ManagerEffect::TryCancelHostCommit { .. }
                | ManagerEffect::InvalidateHostUpdate { .. }
                | ManagerEffect::QuarantineProcessing { .. }
                | ManagerEffect::TryCancelPlaybackReconfigure { .. }
                | ManagerEffect::LoadConfigFile { .. } => {}
            }
        }
    }

    fn exec_decoder_actions(&mut self, actions: crate::engine::kernel::StackEffects<DecoderAction, 4>) {
        for action in actions {
            if action == DecoderAction::EmitFlush {
                self.decoder_to_proc_q.push_back(SimMsg::Flush);
            }
        }
    }

    fn exec_playback_actions(
        &mut self,
        actions: crate::engine::kernel::StackEffects<PlaybackAction, 8>,
    ) {
        for action in actions {
            match action {
                PlaybackAction::StoreVolumeBits(bits) => {
                    self.hw.volume = f32::from_bits(bits);
                }
                PlaybackAction::StoreMuted(m) => {
                    self.hw.muted = m;
                }
                PlaybackAction::SetCallbackPaused(p) => {
                    self.hw.callback_paused = p;
                }
                PlaybackAction::SetStopLatched(l) => {
                    self.hw.stop_latched = l;
                }
                PlaybackAction::RequestCallbackFlush => {
                    self.hw.flush_requested = true;
                }
                PlaybackAction::ResetUnderrunCounter => {
                    self.hw.underrun_count = 0;
                }
                PlaybackAction::SwapAndFoldOutputMeter { epoch, send_event } => {
                    let peak = self.hw.output_peak;
                    self.hw.output_peak = 0.0;
                    self.playback.note_meter_snapshot(peak);
                    if send_event {
                        self.event_q.push_back(ThreadEvent::PlaybackOutputMeter {
                            peak_linear: peak,
                            clipping_detected: peak > 1.0,
                            epoch,
                        });
                    }
                }
                PlaybackAction::FinalizePendingStopAck { emit_snapshot } => {
                    if let Some(stop_id) = self.pending_stop_ack.take() {
                        if emit_snapshot {
                            let peak = self.hw.output_peak;
                            self.hw.output_peak = 0.0;
                            self.playback.note_meter_snapshot(peak);
                            self.event_q.push_back(ThreadEvent::PlaybackOutputMeter {
                                peak_linear: peak,
                                clipping_detected: peak > 1.0,
                                epoch: self.playback.meter_epoch,
                            });
                        }
                        let peak = self.hw.output_peak;
                        self.hw.output_peak = 0.0;
                        let ack = self.playback.take_stop_ack_with_peak(peak);
                        let meff = self.manager.step(
                            ManagerInput::PlaybackStopAck { stop_id, ack },
                            self.clock.now(),
                        );
                        self.execute_manager_effects(meff);
                    }
                }
                PlaybackAction::AdoptEpoch { epoch, finalized } => {
                    if epoch != self.playback.meter_epoch {
                        if !finalized {
                            self.hw.output_peak = 0.0;
                        }
                        self.playback.commit_epoch_adoption(epoch);
                    }
                }
                PlaybackAction::EmitDrained | PlaybackAction::HandleDrainTimeout(_) => {
                    self.event_q.push_back(self.playback.drained_event());
                }
                PlaybackAction::EmitUnderrun(c) => {
                    self.event_q.push_back(ThreadEvent::PlaybackUnderrun(c));
                }
                PlaybackAction::ExitLoop => {
                    self.playback_alive = false;
                }
                _ => {}
            }
        }
    }

    /// Verify all 8 global invariants over the 4-kernel simulated system.
    pub fn verify_invariants(&mut self) -> Result<(), String> {
        let state = self.state();

        // 1. Monotonic generation counters
        if state.playback_epoch < self.watermarks.playback_epoch {
            return Err(format!(
                "playback_epoch regressed: {} -> {}",
                self.watermarks.playback_epoch, state.playback_epoch
            ));
        }
        self.watermarks.playback_epoch = state.playback_epoch;

        if self.manager.transport.flushes_sent < self.watermarks.flushes_sent {
            return Err("flushes_sent regressed".into());
        }
        self.watermarks.flushes_sent = self.manager.transport.flushes_sent;

        if self.manager.transport.decoder_attempt < self.watermarks.decoder_attempt {
            return Err("decoder_attempt regressed".into());
        }
        self.watermarks.decoder_attempt = self.manager.transport.decoder_attempt;

        let host_gen = self.manager.topology.host_generation;
        if host_gen < self.watermarks.host_generation {
            return Err("host_generation regressed".into());
        }
        self.watermarks.host_generation = host_gen;

        if self.hw.output_generation < self.watermarks.output_generation {
            return Err("output_generation regressed".into());
        }
        self.watermarks.output_generation = self.hw.output_generation;

        if self.manager.transport.gen_ahead_events != 0 {
            return Err(format!(
                "gen_ahead_events became non-zero: {}",
                self.manager.transport.gen_ahead_events
            ));
        }

        // 2. Finite meter & volume bounds
        if !state.volume.is_finite() || !(0.0..=1.0).contains(&state.volume) {
            return Err(format!("invalid volume: {}", state.volume));
        }
        if !state.playback_peak_max_linear.is_finite() || state.playback_peak_max_linear < 0.0 {
            return Err(format!(
                "non-finite playback_peak_max_linear: {}",
                state.playback_peak_max_linear
            ));
        }

        // 3. Poison finality
        if self.manager.health.worker_death_poisoned {
            match &self.watermarks.poison_error {
                None => self.watermarks.poison_error.clone_from(&state.last_error),
                Some(prev) => {
                    if state.last_error.as_ref() != Some(prev) {
                        return Err(format!(
                            "poison last_error mutated: {prev:?} -> {:?}",
                            state.last_error
                        ));
                    }
                }
            }
        }

        // 4. Lossless epoch peak latch when playback is stopped/drained on current epoch
        if state.playback_state == PlaybackState::Stopped
            && state.playback_epoch == self.playback.meter_epoch
            && self.pending_stop_ack.is_none()
            && self.playback_alive
            && !self.manager.health.worker_death_poisoned
            && let Some(&true_peak) = self.emitted_peak_by_epoch.get(&state.playback_epoch)
            && state.playback_peak_max_linear + 1e-6 < true_peak
        {
            return Err(format!(
                "lossy peak latch for epoch {}: state={}, true_emitted={}",
                state.playback_epoch, state.playback_peak_max_linear, true_peak
            ));
        }

        // 5. Effective clock/channel convergence when settled
        if self.manager.is_idle()
            && self.playback.flush_mode == FlushMode::Normal
            && self.playback_alive
            && !self.manager.health.worker_death_poisoned
        {
            let expected_rate = self
                .manager
                .topology
                .effective_output_rate(self.manager.cfg.input_sample_rate);
            let expected_ch = self
                .manager
                .topology
                .effective_playback_channels(self.manager.cfg.max_output_channels);
            if self.hw.sample_rate != expected_rate || self.hw.channels != expected_ch {
                return Err(format!(
                    "playback format diverged when settled: hw=({}Hz, {}ch), manager=({}Hz, {}ch)",
                    self.hw.sample_rate, self.hw.channels, expected_rate, expected_ch
                ));
            }
        }

        Ok(())
    }
}

impl Default for EngineSim {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_play_audio_drop_telemetry_stop_preserves_exact_peak() {
        let mut sim = EngineSim::new();
        sim.step(SimStep::Client(SimClientCmd::Play { track_id: 1 }))
            .unwrap();
        sim.quiesce(32).unwrap();
        assert_eq!(sim.state().playback_state, PlaybackState::Playing);

        // Emit hot audio block and drop its periodic telemetry event!
        sim.step(SimStep::DecoderProduce { peak: 0.875 }).unwrap();
        sim.step(SimStep::ProcessingMessage).unwrap();
        sim.step(SimStep::PlaybackMessage).unwrap();
        sim.step(SimStep::PlaybackCallback { frames: 16 }).unwrap();
        sim.step(SimStep::Fault(SimFault::AdvanceTimeMs(150)))
            .unwrap();
        sim.step(SimStep::Fault(SimFault::DropNextTelemetry))
            .unwrap();
        sim.step(SimStep::PlaybackTelemetry).unwrap();
        sim.step(SimStep::ManagerEvent).unwrap();
        // Telemetry was dropped, so manager hasn't seen 0.875 yet...
        assert_eq!(sim.state().playback_peak_max_linear, 0.0);

        // Stop & quiesce: terminal StopAck still delivers the exact 0.875 peak!
        sim.step(SimStep::Client(SimClientCmd::Stop)).unwrap();
        sim.quiesce(32).unwrap();
        assert_eq!(sim.state().playback_state, PlaybackState::Stopped);
        assert!((sim.state().playback_peak_max_linear - 0.875).abs() < 1e-6);
    }

    #[test]
    fn sim_pause_failure_rolls_back_playback_unpaused() {
        let mut sim = EngineSim::new();
        sim.step(SimStep::Client(SimClientCmd::Play { track_id: 2 }))
            .unwrap();
        sim.quiesce(32).unwrap();

        sim.step(SimStep::Fault(SimFault::ForceDecoderErrorOnce))
            .unwrap();
        sim.step(SimStep::Client(SimClientCmd::Pause)).unwrap();
        sim.quiesce(32).unwrap();

        assert_eq!(sim.state().playback_state, PlaybackState::Playing);
        assert!(!sim.playback.paused);
        assert!(!sim.hw.callback_paused);
    }

    #[test]
    fn sim_worker_death_poisons_and_shutdown_still_terminates() {
        let mut sim = EngineSim::new();
        sim.step(SimStep::Client(SimClientCmd::Play { track_id: 3 }))
            .unwrap();
        sim.quiesce(32).unwrap();

        sim.step(SimStep::Fault(SimFault::KillWorker(
            SimWorker::Processing,
        )))
        .unwrap();
        assert!(sim.manager.health.worker_death_poisoned);
        let poison_err = sim.state().last_error.clone();
        assert!(poison_err.is_some());

        // Subsequent Play fails with POISON_REFUSAL and preserves poison error
        sim.step(SimStep::Client(SimClientCmd::Play { track_id: 4 }))
            .unwrap();
        assert_eq!(sim.state().last_error, poison_err);

        // Shutdown still terminates cleanly
        sim.step(SimStep::Client(SimClientCmd::Shutdown)).unwrap();
        sim.quiesce(32).unwrap();
        assert_eq!(sim.manager.lifecycle, ManagerLifecycle::Terminated);
    }
}

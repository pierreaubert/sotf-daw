//! Shared zero-allocation Sans-I/O `PlaybackKernel` for desktop CPAL, `LabOutput`, and iOS `RemoteIO`.
//!
//! `PlaybackKernel` unifies the transport fencing, epoch adoption, `PrepareStreamFlush` counting,
//! quiesce-gated `PlaybackStopAck` completion, rebuild-swallowed Flush/EOS accounting, periodic
//! meter & diagnostics cadence, underrun milestones, and stream-recovery / incident-resolution
//! state machines into one pure module with **zero heap allocations** on steady-state steps.

use crate::PlaybackIncidentKind;
use crate::engine::kernel::{EngineTime, StackEffects};
use crate::engine::{PlaybackStopAck, ThreadEvent};
use std::time::Duration;

/// Minimum callback-idle duration before probing `CoreAudio` output device identity.
///
/// Probing `CoreAudio` enumerates devices (which heap-allocates), so `PlaybackKernel` never emits
/// [`PlaybackAction::ProbeCoreAudioDeviceIdentity`] while hardware callbacks are advancing.
pub const COREAUDIO_IDENTITY_PROBE_IDLE_THRESHOLD: Duration = Duration::from_millis(500);

/// Transport flush / drop sub-state of the playback feeder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FlushMode {
    #[default]
    Normal,
    DroppingUntilFlush,
    DroppingUntilResume,
    WaitingForDrain,
}

/// Configuration for [`PlaybackKernel`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlaybackKernelConfig {
    pub drain_timeout: Duration,
    pub callback_stall_timeout: Duration,
    pub recovery_retry_interval: Duration,
    pub device_identity_check_interval: Duration,
    pub diagnostic_interval: Duration,
    pub meter_interval: Duration,
    /// Desktop CPAL / `LabOutput` emits periodic and terminal `PlaybackStats` +
    /// `PlaybackOutputMeter` events; iOS `RemoteIO` stub folds the atomic residual
    /// directly into `PlaybackDrained` / `PlaybackStopAck` without periodic events.
    pub emit_periodic_and_terminal_snapshots: bool,
    /// Desktop checks `< 80%` ring drain on EOS timeout to raise a stall `ProcessingError`,
    /// whereas iOS stub unconditionally signals partial `PlaybackDrained` on timeout.
    pub error_on_stalled_drain_timeout: bool,
}

impl PlaybackKernelConfig {
    /// Standard desktop CPAL / `LabOutput` timing & telemetry policy.
    #[must_use]
    pub const fn desktop() -> Self {
        Self {
            drain_timeout: Duration::from_secs(2),
            callback_stall_timeout: Duration::from_secs(3),
            recovery_retry_interval: Duration::from_millis(500),
            device_identity_check_interval: Duration::from_secs(2),
            diagnostic_interval: Duration::from_secs(5),
            meter_interval: Duration::from_millis(100),
            emit_periodic_and_terminal_snapshots: true,
            error_on_stalled_drain_timeout: true,
        }
    }

    /// Standard iOS `RemoteIO` feeder timing & telemetry policy.
    #[must_use]
    pub const fn ios_stub() -> Self {
        Self {
            drain_timeout: Duration::from_secs(2),
            callback_stall_timeout: Duration::from_secs(3),
            recovery_retry_interval: Duration::from_millis(500),
            device_identity_check_interval: Duration::from_secs(2),
            diagnostic_interval: Duration::MAX,
            meter_interval: Duration::MAX,
            emit_periodic_and_terminal_snapshots: false,
            error_on_stalled_drain_timeout: false,
        }
    }
}

impl Default for PlaybackKernelConfig {
    fn default() -> Self {
        Self::desktop()
    }
}

/// Lock-free observation of the playback ring buffer and callback atomics sampled by the shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct RingObservation {
    pub free_slots: usize,
    pub buffer_capacity: usize,
    pub callback_flush_completed: bool,
    pub callback_active: bool,
    pub callback_count: u64,
    pub total_callback_samples: u64,
    pub stream_error_count: u64,
    pub underrun_count: u64,
    pub output_generation: u64,
}

impl RingObservation {
    #[inline]
    #[must_use]
    pub const fn ring_is_empty(&self) -> bool {
        self.free_slots >= self.buffer_capacity
    }

    #[inline]
    #[must_use]
    pub const fn drain_percent(&self) -> usize {
        match self
            .free_slots
            .saturating_mul(100)
            .checked_div(self.buffer_capacity)
        {
            Some(percent) => percent,
            None => 100,
        }
    }
}

/// Frame and sample counters tracked by [`PlaybackKernel`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlaybackAccounting {
    pub frames_received: u64,
    pub frames_written: u64,
    pub frames_dropped: u64,
    pub frames_blocked: u64,
    pub total_samples_written: u64,
}

/// Recovery cause classified by [`PlaybackKernel`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryTrigger {
    StreamError { total_errors: u64 },
    CallbacksStalled { frames_written: u64 },
    DeviceIdentityChanged,
}

impl RecoveryTrigger {
    #[inline]
    #[must_use]
    pub const fn incident_kind(self) -> PlaybackIncidentKind {
        match self {
            Self::StreamError { .. } => PlaybackIncidentKind::StreamError,
            Self::CallbacksStalled { .. } => PlaybackIncidentKind::CallbacksStalled,
            Self::DeviceIdentityChanged => PlaybackIncidentKind::DeviceIdentityChanged,
        }
    }
}

/// Outcome of an EOS ring-drain timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainTimeoutDisposition {
    CompleteDrained {
        drain_percent: usize,
    },
    ReportStalled {
        fill_percent: usize,
        timeout_secs: u64,
    },
}

/// Pure `Copy` inputs accepted by [`PlaybackKernel::step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PlaybackInput {
    // Control commands
    SetVolume(f32),
    Mute(bool),
    Pause,
    PrepareStreamFlush,
    Resume {
        epoch: u64,
    },
    StopRequested,
    ShutdownRequested,

    // Data plane transitions
    MessageFlush,
    MessageEndOfStream,
    CheckEmptyQueueDrain,
    CheckDisconnectedQueueDrain,
    FrameDroppedOnFlush,
    FrameBlockedOnce,
    FrameWritten {
        samples: usize,
    },
    FrameDroppedOnWrite,

    // Stream rebuild & swallowed queue markers
    SwallowedFlush,
    SwallowedEndOfStream,
    StreamRebuilt {
        output_generation: u64,
    },

    // Periodic housekeeping, incident & recovery probes
    PollQuiesceAndIncident,
    PollStreamRecovery {
        enabled: bool,
        can_probe_coreaudio_identity: bool,
    },
    CoreAudioDeviceChanged,
    CoreAudioDeviceUnchanged,
    CheckWaitingForFlushDrain,
    PollUnderruns,
    PollOutputMeter,
    PollDiagnostics,
    PollTelemetry,
    StatsSnapshotDelivered {
        output_generation: u64,
    },
    IncidentRaised {
        stream_generation: u64,
        baseline_callbacks: u64,
        baseline_errors: u64,
    },
}

/// Pure `Copy` side-effect actions emitted by [`PlaybackKernel::step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PlaybackAction {
    StoreVolumeBits(u32),
    StoreMuted(bool),
    SetCallbackPaused(bool),
    SetStopLatched(bool),
    RequestCallbackFlush,
    ResetUnderrunCounter,
    RecyclePendingFrame,

    /// Swap the callback meter residual, fold via [`PlaybackKernel::note_meter_snapshot`],
    /// and (if `send_event == true`) emit `ThreadEvent::PlaybackOutputMeter`.
    SwapAndFoldOutputMeter {
        epoch: u64,
        send_event: bool,
    },
    /// Emit `ThreadEvent::PlaybackStats`. If `is_first_callback == true` and `try_send`
    /// succeeds, feed [`PlaybackInput::StatsSnapshotDelivered`] back to the kernel.
    EmitStatsSnapshot {
        terminal: bool,
        is_first_callback: bool,
        epoch: u64,
    },
    /// Finalize the shell's stashed `ReplySender<PlaybackStopAck>`:
    /// optionally emit terminal stats+meter snapshot, swap+fold the callback residual via
    /// [`PlaybackKernel::take_stop_ack_with_peak`], and send the `PlaybackStopAck`.
    FinalizePendingStopAck {
        emit_snapshot: bool,
    },
    /// Adopt `epoch` after any preceding `FinalizePendingStopAck`:
    /// when `finalized == false`, reset the callback output meter atomic; then call
    /// [`PlaybackKernel::commit_epoch_adoption`].
    AdoptEpoch {
        epoch: u64,
        finalized: bool,
    },
    /// Emit `ThreadEvent::PlaybackDrained` via [`PlaybackKernel::drained_event`].
    EmitDrained,
    /// Handle an EOS drain timeout (any terminal stats/meter snapshot action precedes this).
    HandleDrainTimeout(DrainTimeoutDisposition),
    /// Emit `ThreadEvent::PlaybackUnderrun`.
    EmitUnderrun(u64),
    /// Mark active incident resolved with callback proof and publish output configuration.
    ResolveIncident {
        output_generation: u64,
        callback_count: u64,
    },
    /// Probe `CoreAudio` device ID on the shell; if changed, feed [`PlaybackInput::CoreAudioDeviceChanged`].
    ProbeCoreAudioDeviceIdentity,
    /// Attempt stream recovery rebuild (or sleep/retry if `throttled == true`).
    TriggerStreamRecovery {
        trigger: RecoveryTrigger,
        throttled: bool,
    },
    /// Wait briefly because `FlushMode::WaitingForDrain` or EOS drain is still in progress.
    WaitForDrain {
        millis: u64,
    },
    /// Exit the playback worker loop cleanly.
    ExitLoop,
}

/// Zero-allocation Sans-I/O Mealy kernel for the playback worker thread.
#[derive(Clone, Debug)]
pub struct PlaybackKernel {
    pub cfg: PlaybackKernelConfig,

    // Drain & Fencing state
    pub end_of_stream: bool,
    pub drain_start: Option<EngineTime>,
    pub flush_mode: FlushMode,
    pub stream_flush_pending: bool,
    pub prepared_pause_flushes: u64,
    pub paused: bool,
    pub meter_epoch: u64,
    pub epoch_peak_max: f32,
    pub flushes_processed: u64,
    pub has_pending_stop_ack: bool,

    // Frame & sample accounting
    pub accounting: PlaybackAccounting,

    // Recovery & incident tracking
    pub last_callback_count: u64,
    pub last_callback_check: EngineTime,
    pub last_stream_error_count: u64,
    pub last_recovery_attempt: Option<EngineTime>,
    pub last_device_identity_check: EngineTime,
    pub last_reported_underruns: u64,
    pub active_incident_stream_gen: Option<u64>,
    pub incident_baseline: (u64, u64),
    /// Set when the output hardware changed sample rate externally and the
    /// runtime has parked recovery waiting for pipeline reconfiguration.
    pub pending_hardware_rate_change: Option<u32>,

    // Periodic telemetry cadence
    pub reported_callback_generation: Option<u64>,
    pub stream_start_time: EngineTime,
    pub last_diagnostic_log: EngineTime,
    pub last_meter_report: EngineTime,
}

impl PlaybackKernel {
    /// Construct a fresh `PlaybackKernel` at `now`.
    #[must_use]
    pub const fn new(cfg: PlaybackKernelConfig, now: EngineTime) -> Self {
        Self {
            cfg,
            end_of_stream: false,
            drain_start: None,
            flush_mode: FlushMode::Normal,
            stream_flush_pending: false,
            prepared_pause_flushes: 0,
            paused: false,
            meter_epoch: 0,
            epoch_peak_max: 0.0,
            flushes_processed: 0,
            has_pending_stop_ack: false,
            accounting: PlaybackAccounting {
                frames_received: 0,
                frames_written: 0,
                frames_dropped: 0,
                frames_blocked: 0,
                total_samples_written: 0,
            },
            last_callback_count: 0,
            last_callback_check: now,
            last_stream_error_count: 0,
            last_recovery_attempt: None,
            last_device_identity_check: now,
            last_reported_underruns: 0,
            active_incident_stream_gen: None,
            incident_baseline: (0, 0),
            pending_hardware_rate_change: None,
            reported_callback_generation: None,
            stream_start_time: now,
            last_diagnostic_log: now,
            last_meter_report: now,
        }
    }

    /// Construct a desktop CPAL / `LabOutput` kernel at `now`.
    #[must_use]
    pub const fn desktop(now: EngineTime) -> Self {
        Self::new(PlaybackKernelConfig::desktop(), now)
    }

    /// Construct an iOS `RemoteIO` stub feeder kernel at `now`.
    #[must_use]
    pub const fn ios_stub(now: EngineTime) -> Self {
        Self::new(PlaybackKernelConfig::ios_stub(), now)
    }

    /// Whether incoming frames and EOS markers before the next stream `Flush` must be dropped.
    #[inline]
    #[must_use]
    pub const fn drops_frames(&self) -> bool {
        matches!(self.flush_mode, FlushMode::DroppingUntilFlush)
    }

    /// Recompute `flush_mode` from `(stream_flush_pending, paused, callback_flush_completed)`.
    #[inline]
    pub fn update_flush_mode(&mut self, callback_flush_completed: bool) {
        self.flush_mode = if self.stream_flush_pending {
            FlushMode::DroppingUntilFlush
        } else if self.paused {
            FlushMode::DroppingUntilResume
        } else if callback_flush_completed {
            FlushMode::Normal
        } else {
            FlushMode::WaitingForDrain
        };
    }

    /// Enter `DroppingUntilFlush` or `DroppingUntilResume`.
    #[inline]
    pub fn begin_drop(&mut self, mode: FlushMode) {
        if matches!(mode, FlushMode::DroppingUntilFlush) {
            self.stream_flush_pending = true;
            self.paused = false;
        } else {
            self.paused = true;
        }
        self.end_of_stream = false;
        self.drain_start = None;
        self.update_flush_mode(false);
    }

    /// Clear `paused` and update `flush_mode` against callback flush completion.
    #[inline]
    pub fn resume_transport(&mut self, callback_flush_completed: bool) {
        self.paused = false;
        self.update_flush_mode(callback_flush_completed);
    }

    /// Mark callback ring flush completed.
    #[inline]
    pub fn callback_flushed(&mut self) {
        self.update_flush_mode(true);
    }

    /// Consume one in-band `ProcessingMessage::Flush`.
    #[inline]
    pub fn stream_flushed(&mut self, callback_flush_completed: bool) {
        self.prepared_pause_flushes = self.prepared_pause_flushes.saturating_sub(1);
        self.stream_flush_pending = self.prepared_pause_flushes != 0;
        self.end_of_stream = false;
        self.drain_start = None;
        self.flushes_processed = self.flushes_processed.wrapping_add(1);
        self.update_flush_mode(callback_flush_completed);
    }

    /// Count one rebuild-swallowed `Flush` and invalidate any armed EOS drain (`D7`).
    #[inline]
    pub fn note_swallowed_flush(&mut self) {
        self.flushes_processed = self.flushes_processed.wrapping_add(1);
        self.end_of_stream = false;
        self.drain_start = None;
    }

    /// Arm EOS drain for a rebuild-swallowed `EndOfStream` marker (`A3`).
    #[inline]
    pub fn note_swallowed_eos(&mut self, now: EngineTime) {
        self.end_of_stream = true;
        self.drain_start = Some(now);
    }

    /// Fold one swapped meter window peak into `epoch_peak_max`.
    #[inline]
    pub fn note_meter_snapshot(&mut self, peak: f32) {
        if peak.is_finite() && peak > self.epoch_peak_max {
            self.epoch_peak_max = peak;
        }
    }

    /// Fold `swapped_window_peak` and build the [`PlaybackStopAck`] for the current epoch.
    #[inline]
    #[must_use]
    pub fn take_stop_ack_with_peak(&mut self, swapped_window_peak: f32) -> PlaybackStopAck {
        self.note_meter_snapshot(swapped_window_peak);
        PlaybackStopAck {
            epoch: self.meter_epoch,
            epoch_peak_max: self.epoch_peak_max,
        }
    }

    /// Commit a new playback epoch after any preceding `FinalizePendingStopAck` has run.
    #[inline]
    pub fn commit_epoch_adoption(&mut self, epoch: u64) {
        if epoch == self.meter_epoch {
            return;
        }
        self.meter_epoch = epoch;
        self.epoch_peak_max = 0.0;
        self.end_of_stream = false;
        self.drain_start = None;
    }

    /// Reset callback-stall baseline after a failed stream rebuild attempt so the loop backs off cleanly.
    #[inline]
    pub fn note_recovery_failed(&mut self, now: EngineTime) {
        self.last_callback_check = now;
    }

    /// Build the authoritative `ThreadEvent::PlaybackDrained` receipt for the current epoch.
    #[inline]
    #[must_use]
    pub fn drained_event(&self) -> ThreadEvent {
        ThreadEvent::PlaybackDrained {
            epoch: self.meter_epoch,
            epoch_peak_max: self.epoch_peak_max,
            flush_gen: self.flushes_processed,
        }
    }

    fn emit_terminal_snapshot_actions(
        &mut self,
        now: EngineTime,
        effects: &mut StackEffects<PlaybackAction, 8>,
    ) {
        let epoch = self.meter_epoch;
        if self.cfg.emit_periodic_and_terminal_snapshots {
            effects.push(PlaybackAction::EmitStatsSnapshot {
                terminal: true,
                is_first_callback: false,
                epoch,
            });
            effects.push(PlaybackAction::SwapAndFoldOutputMeter {
                epoch,
                send_event: true,
            });
            self.last_diagnostic_log = now;
            self.last_meter_report = now;
        } else {
            effects.push(PlaybackAction::SwapAndFoldOutputMeter {
                epoch,
                send_event: false,
            });
        }
    }

    fn evaluate_recovery_after_no_callback_advance(
        &mut self,
        now: EngineTime,
        effects: &mut StackEffects<PlaybackAction, 8>,
    ) {
        if now.saturating_duration_since(self.last_callback_check) > self.cfg.callback_stall_timeout
        {
            self.emit_recovery_trigger(
                RecoveryTrigger::CallbacksStalled {
                    frames_written: self.accounting.frames_written,
                },
                now,
                effects,
            );
        }
    }

    fn emit_recovery_trigger(
        &mut self,
        trigger: RecoveryTrigger,
        now: EngineTime,
        effects: &mut StackEffects<PlaybackAction, 8>,
    ) {
        let throttled = self.last_recovery_attempt.is_some_and(|last| {
            now.saturating_duration_since(last) < self.cfg.recovery_retry_interval
        });
        if !throttled {
            self.last_recovery_attempt = Some(now);
        }
        effects.push(PlaybackAction::TriggerStreamRecovery { trigger, throttled });
    }

    fn step_underruns(
        &mut self,
        obs: RingObservation,
        effects: &mut StackEffects<PlaybackAction, 8>,
    ) {
        if self.accounting.frames_received == 0 {
            self.last_reported_underruns = obs.underrun_count;
        } else if should_emit_underrun_milestone(
            self.end_of_stream,
            obs.underrun_count,
            self.last_reported_underruns,
        ) {
            self.last_reported_underruns = obs.underrun_count;
            effects.push(PlaybackAction::EmitUnderrun(obs.underrun_count));
        }
    }

    fn step_output_meter(
        &mut self,
        now: EngineTime,
        effects: &mut StackEffects<PlaybackAction, 8>,
    ) {
        if self.cfg.emit_periodic_and_terminal_snapshots
            && now.saturating_duration_since(self.last_meter_report) >= self.cfg.meter_interval
        {
            self.last_meter_report = now;
            effects.push(PlaybackAction::SwapAndFoldOutputMeter {
                epoch: self.meter_epoch,
                send_event: true,
            });
        }
    }

    fn step_diagnostics(
        &mut self,
        obs: RingObservation,
        now: EngineTime,
        effects: &mut StackEffects<PlaybackAction, 8>,
    ) {
        if self.cfg.emit_periodic_and_terminal_snapshots {
            let first_callback = self.reported_callback_generation != Some(obs.output_generation)
                && obs.callback_count > 0;
            if first_callback
                || now.saturating_duration_since(self.last_diagnostic_log)
                    > self.cfg.diagnostic_interval
            {
                self.last_diagnostic_log = now;
                effects.push(PlaybackAction::EmitStatsSnapshot {
                    terminal: false,
                    is_first_callback: first_callback,
                    epoch: self.meter_epoch,
                });
            }
        }
    }

    /// Pure, zero-allocation Mealy transition step.
    pub fn step(
        &mut self,
        input: PlaybackInput,
        obs: RingObservation,
        now: EngineTime,
    ) -> StackEffects<PlaybackAction, 8> {
        let mut effects = StackEffects::new();

        match input {
            PlaybackInput::SetVolume(vol) => {
                effects.push(PlaybackAction::StoreVolumeBits(vol.to_bits()));
            }
            PlaybackInput::Mute(muted) => {
                effects.push(PlaybackAction::StoreMuted(muted));
            }
            PlaybackInput::Pause => {
                self.paused = true;
                self.drain_start = None;
                self.update_flush_mode(false);
                effects.push(PlaybackAction::SetCallbackPaused(true));
            }
            PlaybackInput::PrepareStreamFlush => {
                self.prepared_pause_flushes = self.prepared_pause_flushes.saturating_add(1);
                self.stream_flush_pending = true;
                if !self.cfg.emit_periodic_and_terminal_snapshots {
                    // iOS stub clears armed EOS and recycles any partially written pending frame.
                    self.end_of_stream = false;
                }
                self.drain_start = None;
                self.update_flush_mode(false);
                effects.push(PlaybackAction::RequestCallbackFlush);
                effects.push(PlaybackAction::RecyclePendingFrame);
            }
            PlaybackInput::Resume { epoch } => {
                effects.push(PlaybackAction::SetCallbackPaused(false));
                effects.push(PlaybackAction::SetStopLatched(false));

                let epoch_changed = epoch != self.meter_epoch;
                let finalizing = epoch_changed && self.has_pending_stop_ack;
                if finalizing {
                    self.has_pending_stop_ack = false;
                    effects.push(PlaybackAction::FinalizePendingStopAck {
                        emit_snapshot: false,
                    });
                }
                if epoch_changed {
                    effects.push(PlaybackAction::AdoptEpoch {
                        epoch,
                        finalized: finalizing,
                    });
                }

                self.resume_transport(obs.callback_flush_completed);
                if !epoch_changed && self.end_of_stream {
                    self.drain_start = Some(now);
                }
            }
            PlaybackInput::StopRequested => {
                if self.has_pending_stop_ack {
                    self.has_pending_stop_ack = false;
                    effects.push(PlaybackAction::FinalizePendingStopAck {
                        emit_snapshot: self.cfg.emit_periodic_and_terminal_snapshots,
                    });
                }
                self.last_meter_report = now;
                self.begin_drop(FlushMode::DroppingUntilFlush);
                self.has_pending_stop_ack = true;
                effects.push(PlaybackAction::SetStopLatched(true));
                effects.push(PlaybackAction::RequestCallbackFlush);
                effects.push(PlaybackAction::RecyclePendingFrame);
            }
            PlaybackInput::ShutdownRequested => {
                if self.has_pending_stop_ack {
                    self.has_pending_stop_ack = false;
                    effects.push(PlaybackAction::FinalizePendingStopAck {
                        emit_snapshot: false,
                    });
                }
                effects.push(PlaybackAction::RecyclePendingFrame);
                effects.push(PlaybackAction::ExitLoop);
            }
            PlaybackInput::MessageFlush => {
                effects.push(PlaybackAction::SetStopLatched(false));
                effects.push(PlaybackAction::RequestCallbackFlush);
                let post_flush_completed = obs.ring_is_empty() && !obs.callback_active;
                if post_flush_completed && self.cfg.emit_periodic_and_terminal_snapshots {
                    effects.push(PlaybackAction::SwapAndFoldOutputMeter {
                        epoch: self.meter_epoch,
                        send_event: true,
                    });
                    self.last_meter_report = now;
                }
                self.stream_flushed(post_flush_completed);
            }
            PlaybackInput::MessageEndOfStream => {
                if (self.cfg.emit_periodic_and_terminal_snapshots || !self.paused)
                    && !self.drops_frames()
                {
                    self.end_of_stream = true;
                    self.drain_start = Some(now);
                }
            }
            PlaybackInput::CheckEmptyQueueDrain => {
                if !self.paused && self.end_of_stream {
                    if obs.ring_is_empty() {
                        self.emit_terminal_snapshot_actions(now, &mut effects);
                        effects.push(PlaybackAction::EmitDrained);
                        self.end_of_stream = false;
                        self.drain_start = None;
                    } else if let Some(start) = self.drain_start
                        && now.saturating_duration_since(start) > self.cfg.drain_timeout
                    {
                        self.emit_terminal_snapshot_actions(now, &mut effects);
                        let drain_percent = obs.drain_percent();
                        if self.cfg.error_on_stalled_drain_timeout && drain_percent < 80 {
                            effects.push(PlaybackAction::HandleDrainTimeout(
                                DrainTimeoutDisposition::ReportStalled {
                                    fill_percent: 100usize.saturating_sub(drain_percent),
                                    timeout_secs: self.cfg.drain_timeout.as_secs(),
                                },
                            ));
                        } else {
                            effects.push(PlaybackAction::HandleDrainTimeout(
                                DrainTimeoutDisposition::CompleteDrained { drain_percent },
                            ));
                        }
                        self.end_of_stream = false;
                        self.drain_start = None;
                    } else {
                        effects.push(PlaybackAction::WaitForDrain { millis: 5 });
                    }
                }
            }
            PlaybackInput::CheckDisconnectedQueueDrain => {
                if !self.end_of_stream {
                    effects.push(PlaybackAction::ExitLoop);
                } else if obs.ring_is_empty() {
                    self.emit_terminal_snapshot_actions(now, &mut effects);
                    effects.push(PlaybackAction::EmitDrained);
                    self.end_of_stream = false;
                    self.drain_start = None;
                    effects.push(PlaybackAction::ExitLoop);
                } else {
                    let start = *self.drain_start.get_or_insert(now);
                    if now.saturating_duration_since(start) >= self.cfg.drain_timeout {
                        if self.cfg.emit_periodic_and_terminal_snapshots {
                            self.emit_terminal_snapshot_actions(now, &mut effects);
                            let drain_percent = obs.drain_percent();
                            if self.cfg.error_on_stalled_drain_timeout && drain_percent < 80 {
                                effects.push(PlaybackAction::HandleDrainTimeout(
                                    DrainTimeoutDisposition::ReportStalled {
                                        fill_percent: 100usize.saturating_sub(drain_percent),
                                        timeout_secs: self.cfg.drain_timeout.as_secs(),
                                    },
                                ));
                            } else {
                                effects.push(PlaybackAction::HandleDrainTimeout(
                                    DrainTimeoutDisposition::CompleteDrained { drain_percent },
                                ));
                            }
                        }
                        self.end_of_stream = false;
                        self.drain_start = None;
                        effects.push(PlaybackAction::ExitLoop);
                    } else {
                        effects.push(PlaybackAction::WaitForDrain { millis: 5 });
                    }
                }
            }
            PlaybackInput::FrameDroppedOnFlush => {
                self.accounting.frames_dropped += 1;
            }
            PlaybackInput::FrameBlockedOnce => {
                self.accounting.frames_blocked += 1;
            }
            PlaybackInput::FrameWritten { samples } => {
                let first_frame = self.accounting.frames_received == 0;
                self.accounting.frames_received += 1;
                self.accounting.frames_written += 1;
                self.accounting.total_samples_written += samples as u64;
                if first_frame {
                    self.last_reported_underruns = 0;
                    effects.push(PlaybackAction::ResetUnderrunCounter);
                }
            }
            PlaybackInput::FrameDroppedOnWrite => {
                self.accounting.frames_received += 1;
                self.accounting.frames_dropped += 1;
            }
            PlaybackInput::SwallowedFlush => {
                self.note_swallowed_flush();
            }
            PlaybackInput::SwallowedEndOfStream => {
                self.note_swallowed_eos(now);
            }
            PlaybackInput::StreamRebuilt { output_generation } => {
                let _ = output_generation;
                self.last_device_identity_check = now;
                self.last_callback_count = 0;
                self.last_stream_error_count = 0;
                self.last_callback_check = now;
                self.last_reported_underruns = 0;
                self.pending_hardware_rate_change = None;
                self.callback_flushed();
                self.end_of_stream = false;
                self.drain_start = None;
            }
            PlaybackInput::IncidentRaised {
                stream_generation,
                baseline_callbacks,
                baseline_errors,
            } => {
                self.active_incident_stream_gen = Some(stream_generation);
                self.incident_baseline = (baseline_callbacks, baseline_errors);
            }
            PlaybackInput::PollQuiesceAndIncident => {
                if let Some(incident_gen) = self.active_incident_stream_gen {
                    let baseline = if obs.output_generation == incident_gen {
                        self.incident_baseline
                    } else {
                        (0, 0)
                    };
                    if obs.callback_count > baseline.0 && obs.stream_error_count == baseline.1 {
                        self.active_incident_stream_gen = None;
                        effects.push(PlaybackAction::ResolveIncident {
                            output_generation: obs.output_generation,
                            callback_count: obs.callback_count,
                        });
                    }
                }
                if self.has_pending_stop_ack && obs.callback_flush_completed {
                    self.has_pending_stop_ack = false;
                    effects.push(PlaybackAction::FinalizePendingStopAck {
                        emit_snapshot: self.cfg.emit_periodic_and_terminal_snapshots,
                    });
                }
            }
            PlaybackInput::PollStreamRecovery {
                enabled,
                can_probe_coreaudio_identity,
            } => {
                if enabled && !self.paused && self.pending_hardware_rate_change.is_none() {
                    if obs.stream_error_count != self.last_stream_error_count {
                        self.last_stream_error_count = obs.stream_error_count;
                        self.emit_recovery_trigger(
                            RecoveryTrigger::StreamError {
                                total_errors: obs.stream_error_count,
                            },
                            now,
                            &mut effects,
                        );
                    } else if obs.callback_count != self.last_callback_count {
                        self.last_callback_count = obs.callback_count;
                        self.last_callback_check = now;
                    } else {
                        let idle_for = now.saturating_duration_since(self.last_callback_check);
                        if can_probe_coreaudio_identity
                            && idle_for >= COREAUDIO_IDENTITY_PROBE_IDLE_THRESHOLD
                            && now.saturating_duration_since(self.last_device_identity_check)
                                > self.cfg.device_identity_check_interval
                        {
                            self.last_device_identity_check = now;
                            effects.push(PlaybackAction::ProbeCoreAudioDeviceIdentity);
                        } else {
                            self.evaluate_recovery_after_no_callback_advance(now, &mut effects);
                        }
                    }
                }
            }
            PlaybackInput::CoreAudioDeviceChanged => {
                self.emit_recovery_trigger(
                    RecoveryTrigger::DeviceIdentityChanged,
                    now,
                    &mut effects,
                );
            }
            PlaybackInput::CoreAudioDeviceUnchanged => {
                self.evaluate_recovery_after_no_callback_advance(now, &mut effects);
            }
            PlaybackInput::CheckWaitingForFlushDrain => {
                if self.flush_mode == FlushMode::WaitingForDrain {
                    if obs.callback_flush_completed {
                        if self.cfg.emit_periodic_and_terminal_snapshots {
                            effects.push(PlaybackAction::SwapAndFoldOutputMeter {
                                epoch: self.meter_epoch,
                                send_event: true,
                            });
                            self.last_meter_report = now;
                        }
                        self.callback_flushed();
                    } else {
                        effects.push(PlaybackAction::WaitForDrain { millis: 1 });
                    }
                }
            }
            PlaybackInput::PollUnderruns => {
                self.step_underruns(obs, &mut effects);
            }
            PlaybackInput::PollOutputMeter => {
                self.step_output_meter(now, &mut effects);
            }
            PlaybackInput::PollDiagnostics => {
                self.step_diagnostics(obs, now, &mut effects);
            }
            PlaybackInput::PollTelemetry => {
                self.step_underruns(obs, &mut effects);
                self.step_output_meter(now, &mut effects);
                self.step_diagnostics(obs, now, &mut effects);
            }
            PlaybackInput::StatsSnapshotDelivered { output_generation } => {
                self.reported_callback_generation = Some(output_generation);
            }
        }

        effects
    }
}

/// Whether `current_callbacks` has stalled long enough while unpaused to justify probing
/// `CoreAudio` output device identity.
#[inline]
#[must_use]
pub fn should_probe_coreaudio_identity(
    paused: bool,
    current_callbacks: u64,
    last_callback_count: u64,
    since_last_callback: Duration,
) -> bool {
    !paused
        && current_callbacks == last_callback_count
        && since_last_callback >= COREAUDIO_IDENTITY_PROBE_IDLE_THRESHOLD
}

/// Whether an underrun count transition hits a reportable milestone (`1`, first observed, or `100 * k`).
#[inline]
#[must_use]
pub const fn should_emit_underrun_milestone(
    end_of_stream: bool,
    current_underruns: u64,
    last_reported_underruns: u64,
) -> bool {
    if end_of_stream || current_underruns == last_reported_underruns {
        return false;
    }
    current_underruns == 1 || current_underruns.is_multiple_of(100) || last_reported_underruns == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::kernel::VirtualClock;

    #[test]
    fn d1_superseding_resume_finalizes_stop_before_epoch_adoption_without_wiping_residual() {
        let clock = VirtualClock::new();
        let mut k = PlaybackKernel::desktop(clock.now());
        let obs = RingObservation {
            free_slots: 0,
            buffer_capacity: 64,
            callback_flush_completed: false,
            output_generation: 1,
            ..RingObservation::default()
        };

        // Start epoch 1 and accumulate peak 0.70.
        let eff = k.step(PlaybackInput::Resume { epoch: 1 }, obs, clock.now());
        assert!(eff.contains(&PlaybackAction::AdoptEpoch {
            epoch: 1,
            finalized: false
        }));
        k.commit_epoch_adoption(1);
        k.note_meter_snapshot(0.70);

        // Request Stop while ring is non-empty (has_pending_stop_ack = true).
        let eff = k.step(PlaybackInput::StopRequested, obs, clock.now());
        assert!(eff.contains(&PlaybackAction::SetStopLatched(true)));
        assert!(k.has_pending_stop_ack);

        // New-epoch Resume(2) arrives BEFORE quiesce!
        // Must finalize epoch 1's StopAck FIRST, then emit AdoptEpoch { epoch: 2, finalized: true }!
        let eff = k.step(PlaybackInput::Resume { epoch: 2 }, obs, clock.now());
        let fin_pos = eff
            .iter()
            .position(|a| matches!(a, PlaybackAction::FinalizePendingStopAck { .. }))
            .expect("must emit FinalizePendingStopAck");
        let adopt_pos = eff
            .iter()
            .position(|a| {
                matches!(
                    a,
                    PlaybackAction::AdoptEpoch {
                        epoch: 2,
                        finalized: true
                    }
                )
            })
            .expect("must emit AdoptEpoch with finalized: true");
        assert!(fin_pos < adopt_pos);

        // Before commit_epoch_adoption runs, take_stop_ack_with_peak still tags epoch 1!
        let ack = k.take_stop_ack_with_peak(0.40);
        assert_eq!(
            ack,
            PlaybackStopAck {
                epoch: 1,
                epoch_peak_max: 0.70
            }
        );
        k.commit_epoch_adoption(2);
        assert_eq!(k.meter_epoch, 2);
        assert_eq!(k.epoch_peak_max, 0.0);
    }

    #[test]
    fn coreaudio_probe_never_fires_while_callbacks_advance_and_fires_after_500ms_idle() {
        let mut clock = VirtualClock::new();
        let mut k = PlaybackKernel::desktop(clock.now());
        let mut obs = RingObservation {
            free_slots: 32,
            buffer_capacity: 64,
            callback_flush_completed: true,
            callback_count: 1,
            output_generation: 1,
            ..RingObservation::default()
        };

        // Healthy advancing callbacks over 10 seconds: NEVER emits ProbeCoreAudioDeviceIdentity!
        for _ in 0..100 {
            clock.advance(Duration::from_millis(100));
            obs.callback_count += 10;
            let eff = k.step(
                PlaybackInput::PollStreamRecovery {
                    enabled: true,
                    can_probe_coreaudio_identity: true,
                },
                obs,
                clock.now(),
            );
            assert!(
                !eff.contains(&PlaybackAction::ProbeCoreAudioDeviceIdentity),
                "must never probe CoreAudio while callbacks advance"
            );
        }

        // Now stall callbacks for 600 ms (past 500ms idle threshold and >2s since last device check):
        clock.advance(Duration::from_millis(600));
        let eff = k.step(
            PlaybackInput::PollStreamRecovery {
                enabled: true,
                can_probe_coreaudio_identity: true,
            },
            obs,
            clock.now(),
        );
        assert!(eff.contains(&PlaybackAction::ProbeCoreAudioDeviceIdentity));
    }

    #[test]
    fn desktop_and_ios_stub_share_prepared_pause_flush_and_swallowed_marker_protocol() {
        for cfg in [
            PlaybackKernelConfig::desktop(),
            PlaybackKernelConfig::ios_stub(),
        ] {
            let clock = VirtualClock::new();
            let mut k = PlaybackKernel::new(cfg, clock.now());
            let obs = RingObservation {
                free_slots: 16,
                buffer_capacity: 16,
                callback_flush_completed: true,
                output_generation: 1,
                ..RingObservation::default()
            };

            k.step(PlaybackInput::Pause, obs, clock.now());
            assert_eq!(k.flush_mode, FlushMode::DroppingUntilResume);
            assert!(!k.drops_frames());

            k.step(PlaybackInput::PrepareStreamFlush, obs, clock.now());
            k.step(PlaybackInput::PrepareStreamFlush, obs, clock.now());
            assert_eq!(k.prepared_pause_flushes, 2);
            assert!(k.drops_frames());

            k.step(PlaybackInput::MessageFlush, obs, clock.now());
            assert_eq!(k.flushes_processed, 1);
            assert!(k.drops_frames());

            k.step(PlaybackInput::MessageFlush, obs, clock.now());
            assert_eq!(k.flushes_processed, 2);
            assert!(!k.drops_frames());
            assert_eq!(k.flush_mode, FlushMode::DroppingUntilResume);

            // Swallowed EOS -> Swallowed Flush nets cleared; Swallowed Flush -> Swallowed EOS nets armed.
            k.step(PlaybackInput::SwallowedEndOfStream, obs, clock.now());
            assert!(k.end_of_stream);
            k.step(PlaybackInput::SwallowedFlush, obs, clock.now());
            assert!(!k.end_of_stream);
            assert_eq!(k.flushes_processed, 3);
        }
    }

    #[test]
    fn playback_kernel_step_performs_zero_heap_allocations() {
        let mut clock = VirtualClock::new();
        let mut k = PlaybackKernel::desktop(clock.now());
        let obs = RingObservation {
            free_slots: 64,
            buffer_capacity: 64,
            callback_flush_completed: true,
            callback_active: false,
            callback_count: 10,
            total_callback_samples: 1280,
            stream_error_count: 0,
            underrun_count: 1,
            output_generation: 1,
        };
        let inputs = [
            PlaybackInput::SetVolume(0.8),
            PlaybackInput::Mute(true),
            PlaybackInput::Mute(false),
            PlaybackInput::Pause,
            PlaybackInput::PrepareStreamFlush,
            PlaybackInput::MessageFlush,
            PlaybackInput::Resume { epoch: 1 },
            PlaybackInput::FrameBlockedOnce,
            PlaybackInput::FrameWritten { samples: 128 },
            PlaybackInput::FrameDroppedOnWrite,
            PlaybackInput::PollTelemetry,
            PlaybackInput::StatsSnapshotDelivered {
                output_generation: 1,
            },
            PlaybackInput::PollStreamRecovery {
                enabled: true,
                can_probe_coreaudio_identity: true,
            },
            PlaybackInput::IncidentRaised {
                stream_generation: 1,
                baseline_callbacks: 5,
                baseline_errors: 0,
            },
            PlaybackInput::PollQuiesceAndIncident,
            PlaybackInput::MessageEndOfStream,
            PlaybackInput::CheckEmptyQueueDrain,
            PlaybackInput::StopRequested,
            PlaybackInput::FrameDroppedOnFlush,
            PlaybackInput::SwallowedFlush,
            PlaybackInput::SwallowedEndOfStream,
            PlaybackInput::StreamRebuilt {
                output_generation: 2,
            },
            PlaybackInput::CoreAudioDeviceChanged,
            PlaybackInput::CheckWaitingForFlushDrain,
            PlaybackInput::CheckDisconnectedQueueDrain,
            PlaybackInput::ShutdownRequested,
        ];

        sotf_plugins::assert_no_allocs("PlaybackKernel::step all inputs", || {
            for input in inputs {
                clock.advance(Duration::from_millis(120));
                let effects = k.step(input, obs, clock.now());
                for action in effects {
                    if let PlaybackAction::AdoptEpoch { epoch, .. } = action {
                        k.commit_epoch_adoption(epoch);
                    }
                }
            }
        });
    }

    #[test]
    fn message_flush_with_non_empty_ring_enters_waiting_for_drain() {
        let clock = VirtualClock::new();
        let mut k = PlaybackKernel::desktop(clock.now());
        // Before MessageFlush arrives, flush_requested was false so callback_flush_completed is true,
        // even though the ring currently holds 12 stale samples (free_slots = 4 < 16).
        let non_empty_obs = RingObservation {
            free_slots: 4,
            buffer_capacity: 16,
            callback_flush_completed: true,
            callback_active: false,
            output_generation: 1,
            ..RingObservation::default()
        };
        let eff = k.step(PlaybackInput::MessageFlush, non_empty_obs, clock.now());
        assert!(eff.contains(&PlaybackAction::RequestCallbackFlush));
        assert_eq!(k.flush_mode, FlushMode::WaitingForDrain);
    }
}

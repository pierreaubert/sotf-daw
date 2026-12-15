//! Zero-allocation Sans-I/O Mealy kernel for the decoder thread.
//!
//! `DecoderKernel` governs session lifecycle (`Idle` | `ActiveStream` |
//! `DriverCapture` | `SilentDriver`), monotonic `DecodeAttempt` adoption and
//! cancellation checks, `POSITION_UPDATE_INTERVAL` throttling, and
//! `HAL_RECONNECT_INTERVAL` backoff timing with **zero heap allocations**.

use crate::engine::DecodeAttempt;
use crate::engine::kernel::{EngineTime, StackEffects};
use std::time::Duration;

/// Minimum interval between `ThreadEvent::PositionUpdate` emissions.
pub const POSITION_UPDATE_INTERVAL: Duration = Duration::from_millis(100);

/// Backoff interval between HAL reconnect / cipher-reload attempts.
pub const HAL_RECONNECT_INTERVAL: Duration = Duration::from_secs(1);

/// Explicit session state of the decoder worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DecoderSession {
    #[default]
    Idle,
    ActiveStream {
        paused: bool,
        has_queued_next: bool,
    },
    DriverCapture {
        paused: bool,
        channels: usize,
        explicit_source: bool,
    },
    SilentDriver {
        paused: bool,
        channels: usize,
    },
}

impl DecoderSession {
    #[allow(dead_code)]
    #[inline]
    #[must_use]
    pub const fn is_active_unpaused(self) -> bool {
        match self {
            Self::Idle => false,
            Self::ActiveStream { paused, .. }
            | Self::DriverCapture { paused, .. }
            | Self::SilentDriver { paused, .. } => !paused,
        }
    }

    #[allow(dead_code)]
    #[inline]
    #[must_use]
    pub const fn is_driver_mode(self) -> bool {
        matches!(self, Self::DriverCapture { .. } | Self::SilentDriver { .. })
    }

    #[inline]
    #[must_use]
    pub const fn is_paused(self) -> bool {
        match self {
            Self::Idle => false,
            Self::ActiveStream { paused, .. }
            | Self::DriverCapture { paused, .. }
            | Self::SilentDriver { paused, .. } => paused,
        }
    }
}

/// Pure `Copy` inputs accepted by [`DecoderKernel::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderInput {
    BeginPlay {
        attempt: DecodeAttempt,
        cancelled_through: DecodeAttempt,
    },
    OpenSucceeded {
        attempt: DecodeAttempt,
        cancelled_through: DecodeAttempt,
    },
    OpenFailed,
    StartSilent {
        channels: usize,
    },
    StartCapture {
        channels: usize,
        explicit_source: bool,
    },
    Pause,
    Resume,
    SetQueuedNext(bool),
    Stop,
    StreamEndOfStream,
    PollPositionUpdate,
    #[cfg_attr(not(all(target_os = "macos", feature = "hal")), allow(dead_code))]
    CheckHalReconnect {
        force: bool,
        is_connected: bool,
    },
    #[cfg_attr(not(all(target_os = "macos", feature = "hal")), allow(dead_code))]
    CheckHalCipherReload {
        needs_reload: bool,
    },
    Shutdown,
}

/// Pure `Copy` actions emitted by [`DecoderKernel::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecoderAction {
    EmitFlush,
    StopDecoder,
    ClearStreamMetadata,
    ReplyCancelled,
    ReplyOk,
    EmitPositionUpdate,
    AttemptHalReconnect,
    AttemptHalCipherReload,
    ExitLoop,
}

/// Zero-allocation Sans-I/O Mealy kernel for the decoder worker thread.
#[derive(Clone, Debug)]
pub struct DecoderKernel {
    pub session: DecoderSession,
    pub current_attempt: DecodeAttempt,
    pub last_position_update: EngineTime,
    pub last_hal_reconnect_attempt: Option<EngineTime>,
    pub last_hal_cipher_reload_attempt: Option<EngineTime>,
}

impl DecoderKernel {
    /// Construct a fresh `DecoderKernel` at `now`.
    #[must_use]
    pub fn new(now: EngineTime) -> Self {
        Self {
            session: DecoderSession::Idle,
            current_attempt: 0,
            last_position_update: EngineTime(
                now.0
                    .saturating_sub(POSITION_UPDATE_INTERVAL.as_nanos() as u64),
            ),
            last_hal_reconnect_attempt: None,
            last_hal_cipher_reload_attempt: None,
        }
    }

    /// Whether `now` is past `POSITION_UPDATE_INTERVAL` since the last position update.
    #[inline]
    #[must_use]
    pub const fn position_update_due(&self, now: EngineTime) -> bool {
        now.saturating_duration_since(self.last_position_update)
            .as_nanos()
            >= POSITION_UPDATE_INTERVAL.as_nanos()
    }

    /// Whether a HAL reconnect probe is allowed at `now`.
    #[inline]
    #[must_use]
    pub fn hal_reconnect_due(&self, now: EngineTime, force: bool) -> bool {
        force
            || self.last_hal_reconnect_attempt.is_none_or(|last| {
                now.saturating_duration_since(last) >= HAL_RECONNECT_INTERVAL
            })
    }

    /// Whether a HAL cipher reload is allowed at `now`.
    #[inline]
    #[must_use]
    pub fn hal_cipher_reload_due(&self, now: EngineTime) -> bool {
        self.last_hal_cipher_reload_attempt.is_none_or(|last| {
            now.saturating_duration_since(last) >= HAL_RECONNECT_INTERVAL
        })
    }

    /// Pure, zero-allocation Mealy transition step.
    pub fn step(
        &mut self,
        input: DecoderInput,
        now: EngineTime,
    ) -> StackEffects<DecoderAction, 4> {
        let mut effects = StackEffects::new();
        match input {
            DecoderInput::BeginPlay {
                attempt,
                cancelled_through,
            } => {
                // Flush-before-ack keeps manager flushes_sent / playback counters locked.
                effects.push(DecoderAction::EmitFlush);
                if attempt <= cancelled_through {
                    effects.push(DecoderAction::ReplyCancelled);
                    return effects;
                }
                // Adopt-first: tag identifies async/NACK errors even if open fails.
                self.current_attempt = attempt;
                self.session = DecoderSession::Idle;
                self.last_hal_reconnect_attempt = None;
                self.last_hal_cipher_reload_attempt = None;
                self.last_position_update = EngineTime(
                    now.0
                        .saturating_sub(POSITION_UPDATE_INTERVAL.as_nanos() as u64),
                );
                effects.push(DecoderAction::StopDecoder);
                effects.push(DecoderAction::ClearStreamMetadata);
            }
            DecoderInput::OpenSucceeded {
                attempt,
                cancelled_through,
            } => {
                if attempt <= cancelled_through {
                    self.session = DecoderSession::Idle;
                    effects.push(DecoderAction::StopDecoder);
                    effects.push(DecoderAction::ReplyCancelled);
                } else {
                    self.session = DecoderSession::ActiveStream {
                        paused: false,
                        has_queued_next: false,
                    };
                    effects.push(DecoderAction::ReplyOk);
                }
            }
            DecoderInput::OpenFailed => {
                self.session = DecoderSession::Idle;
                effects.push(DecoderAction::StopDecoder);
            }
            DecoderInput::StartSilent { channels } => {
                self.session = DecoderSession::SilentDriver {
                    paused: false,
                    channels: channels.max(1),
                };
                self.last_hal_reconnect_attempt = None;
                self.last_hal_cipher_reload_attempt = None;
                effects.push(DecoderAction::StopDecoder);
            }
            DecoderInput::StartCapture {
                channels,
                explicit_source,
            } => {
                self.session = DecoderSession::DriverCapture {
                    paused: false,
                    channels: channels.max(1),
                    explicit_source,
                };
                self.last_hal_reconnect_attempt = None;
                self.last_hal_cipher_reload_attempt = None;
                effects.push(DecoderAction::StopDecoder);
            }
            DecoderInput::Pause => {
                match &mut self.session {
                    DecoderSession::Idle => {}
                    DecoderSession::ActiveStream { paused, .. }
                    | DecoderSession::DriverCapture { paused, .. }
                    | DecoderSession::SilentDriver { paused, .. } => {
                        *paused = true;
                    }
                }
                effects.push(DecoderAction::ReplyOk);
            }
            DecoderInput::Resume => {
                match &mut self.session {
                    DecoderSession::Idle => {}
                    DecoderSession::ActiveStream { paused, .. }
                    | DecoderSession::DriverCapture { paused, .. }
                    | DecoderSession::SilentDriver { paused, .. } => {
                        *paused = false;
                    }
                }
                effects.push(DecoderAction::ReplyOk);
            }
            DecoderInput::SetQueuedNext(has_next) => {
                if let DecoderSession::ActiveStream {
                    has_queued_next, ..
                } = &mut self.session
                {
                    *has_queued_next = has_next;
                }
                effects.push(DecoderAction::ReplyOk);
            }
            DecoderInput::Stop => {
                // `current_attempt` is NEVER reset by Stop (only next Play/PlayAt).
                self.session = DecoderSession::Idle;
                self.last_hal_reconnect_attempt = None;
                self.last_hal_cipher_reload_attempt = None;
                effects.push(DecoderAction::StopDecoder);
                effects.push(DecoderAction::ClearStreamMetadata);
                effects.push(DecoderAction::EmitFlush);
                effects.push(DecoderAction::ReplyOk);
            }
            DecoderInput::StreamEndOfStream => {
                self.session = DecoderSession::Idle;
                self.last_position_update = now;
                effects.push(DecoderAction::EmitPositionUpdate);
                effects.push(DecoderAction::StopDecoder);
                effects.push(DecoderAction::ClearStreamMetadata);
            }
            DecoderInput::PollPositionUpdate => {
                if self.position_update_due(now) {
                    self.last_position_update = now;
                    effects.push(DecoderAction::EmitPositionUpdate);
                }
            }
            DecoderInput::CheckHalReconnect {
                force,
                is_connected,
            } => {
                if self.hal_reconnect_due(now, force) {
                    self.last_hal_reconnect_attempt = Some(now);
                    if !is_connected {
                        effects.push(DecoderAction::AttemptHalReconnect);
                    }
                }
            }
            DecoderInput::CheckHalCipherReload { needs_reload } => {
                if needs_reload && self.hal_cipher_reload_due(now) {
                    self.last_hal_cipher_reload_attempt = Some(now);
                    effects.push(DecoderAction::AttemptHalCipherReload);
                }
            }
            DecoderInput::Shutdown => {
                self.session = DecoderSession::Idle;
                effects.push(DecoderAction::ExitLoop);
            }
        }
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::kernel::VirtualClock;

    #[test]
    fn attempt_adopted_before_open_persists_across_stop_and_cancel_is_honored() {
        let mut clock = VirtualClock::new();
        let mut k = DecoderKernel::new(clock.now());

        let eff = k.step(
            DecoderInput::BeginPlay {
                attempt: 1,
                cancelled_through: 0,
            },
            clock.now(),
        );
        assert_eq!(k.current_attempt, 1);
        assert!(eff.contains(&DecoderAction::EmitFlush));

        let eff = k.step(
            DecoderInput::OpenSucceeded {
                attempt: 1,
                cancelled_through: 0,
            },
            clock.now(),
        );
        assert!(eff.contains(&DecoderAction::ReplyOk));
        assert!(k.session.is_active_unpaused());

        // Stop never resets current_attempt!
        let eff = k.step(DecoderInput::Stop, clock.now());
        assert_eq!(k.current_attempt, 1);
        assert_eq!(k.session, DecoderSession::Idle);
        assert!(eff.contains(&DecoderAction::EmitFlush));

        // Pre-cancelled Play(2) with cancelled_through=2 still emits Flush and replies cancelled.
        let eff = k.step(
            DecoderInput::BeginPlay {
                attempt: 2,
                cancelled_through: 2,
            },
            clock.now(),
        );
        assert_eq!(
            eff.as_slice(),
            [DecoderAction::EmitFlush, DecoderAction::ReplyCancelled]
        );
        assert_eq!(k.current_attempt, 1);

        // Zero-alloc check across position updates & HAL reconnect checks.
        sotf_plugins::assert_no_allocs("DecoderKernel::step", || {
            clock.advance(Duration::from_millis(120));
            let pos = k.step(DecoderInput::PollPositionUpdate, clock.now());
            assert_eq!(pos.as_slice(), [DecoderAction::EmitPositionUpdate]);
            let pos2 = k.step(DecoderInput::PollPositionUpdate, clock.now());
            assert!(pos2.is_empty());
        });
    }
}

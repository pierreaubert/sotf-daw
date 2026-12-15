//! Zero-allocation Sans-I/O Mealy kernel for the processing thread.
//!
//! `ProcessingKernel` governs host crossfade / silence-transition planning,
//! bypass state, playback attenuation dB retention across host swaps,
//! GC retirement backlog tracking, and committed host epoch progression with
//! **zero heap allocations**.

use crate::engine::kernel::StackEffects;

/// Host replacements fade for 50 ms on the emitted audio timeline.
pub const CROSSFADE_DURATION_MS: u64 = 50;

/// Maximum queued GC retirements before the processing loop fails loudly.
pub const MAX_PENDING_RETIREMENTS: usize = 64;

/// Active host transition phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HostTransitionState {
    #[default]
    Steady,
    EqualRateCrossfade {
        emitted_frames: usize,
    },
    SilenceTransition {
        emitted_frames: usize,
    },
}

impl HostTransitionState {
    #[inline]
    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Steady)
    }

    #[inline]
    #[must_use]
    pub const fn is_through_silence(self) -> bool {
        matches!(self, Self::SilenceTransition { .. })
    }

    #[allow(dead_code)]
    #[inline]
    #[must_use]
    pub const fn emitted_frames(self) -> usize {
        match self {
            Self::Steady => 0,
            Self::EqualRateCrossfade { emitted_frames }
            | Self::SilenceTransition { emitted_frames } => emitted_frames,
        }
    }
}

/// Pure `Copy` plan produced by [`ProcessingKernel::plan_block`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockPlan {
    pub bypassed: bool,
    pub has_prev_host: bool,
    pub through_silence: bool,
    pub start_frames: usize,
    pub fade_frames: usize,
    pub retire_prev_host: bool,
}

impl BlockPlan {
    /// Compute `(old_gain, new_gain)` for frame `frame_offset` within this block.
    #[inline]
    #[must_use]
    pub fn frame_gains(self, frame_offset: usize) -> (f32, f32) {
        if !self.has_prev_host || self.fade_frames == 0 {
            return (0.0, 1.0);
        }
        let alpha = (self.start_frames.saturating_add(frame_offset) as f64
            / self.fade_frames as f64)
            .min(1.0) as f32;
        if self.through_silence {
            if alpha < 0.5 {
                (1.0 - 2.0 * alpha, 0.0)
            } else {
                (0.0, 2.0 * alpha - 1.0)
            }
        } else {
            ProcessingKernel::convex_crossfade_gains(alpha)
        }
    }
}

/// Pure `Copy` inputs accepted by [`ProcessingKernel::step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProcessingInput {
    SetBypass(bool),
    SetPlaybackVolume(f32),
    CommitHostTransition {
        new_channels: usize,
        old_output_rate: u32,
        new_output_rate: u32,
        new_latency_samples: usize,
        new_plugin_count: usize,
        can_transition: bool,
    },
    ParameterUpdated {
        new_channels: usize,
        new_output_rate: u32,
        new_latency_samples: usize,
    },
    Reset,
    NoteRetirementFlushed {
        remaining_pending: usize,
    },
    NoteRetirementQueued {
        total_pending: usize,
    },
}

/// Pure `Copy` actions emitted by [`ProcessingKernel::step`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProcessingAction {
    RetirePrevHost,
    ApplyPlaybackVolumeDb(f32),
    InvalidPlaybackVolume,
    ResetHostsAndDelays,
    SignalRetirementOverflow,
}

/// Zero-allocation Sans-I/O Mealy kernel for the processing worker thread.
#[derive(Clone, Debug)]
pub struct ProcessingKernel {
    pub playback_volume_db: f32,
    pub transition: HostTransitionState,
    pub committed_host_epoch: u64,
    pub channels: usize,
    #[allow(dead_code)]
    pub sample_rate: u32,
    pub output_sample_rate: u32,
    pub expected_latency_samples: usize,
    pub active_plugin_count: usize,
    pub bypassed: bool,
    pub pending_retirements: usize,
    pub retirement_overflowed: bool,
}

impl ProcessingKernel {
    /// Construct a fresh `ProcessingKernel`.
    #[must_use]
    pub const fn new(channels: usize, sample_rate: u32) -> Self {
        Self {
            playback_volume_db: 0.0,
            transition: HostTransitionState::Steady,
            committed_host_epoch: 0,
            channels,
            sample_rate,
            output_sample_rate: sample_rate,
            expected_latency_samples: 0,
            active_plugin_count: 0,
            bypassed: false,
            pending_retirements: 0,
            retirement_overflowed: false,
        }
    }

    /// Convex (equal-gain) crossfade mixing law: `(1 - alpha, alpha)` clamped to `[0, 1]`.
    #[inline]
    #[must_use]
    pub fn convex_crossfade_gains(alpha: f32) -> (f32, f32) {
        let alpha = alpha.clamp(0.0, 1.0);
        (1.0 - alpha, alpha)
    }

    /// Number of output-rate frames in a 50 ms transition fade.
    #[inline]
    #[must_use]
    pub fn fade_frames_for_rate(output_rate: u32) -> usize {
        (u64::from(output_rate) * CROSSFADE_DURATION_MS)
            .div_ceil(1_000)
            .max(1) as usize
    }

    /// Normalized `[0.0, 1.0]` crossfade progress (`1.0` when steady).
    #[inline]
    #[must_use]
    pub fn crossfade_progress(&self, output_rate: u32) -> f32 {
        match self.transition {
            HostTransitionState::Steady => 1.0,
            HostTransitionState::EqualRateCrossfade { emitted_frames }
            | HostTransitionState::SilenceTransition { emitted_frames } => {
                let fade_frames = Self::fade_frames_for_rate(output_rate);
                (emitted_frames as f64 / fade_frames as f64).min(1.0) as f32
            }
        }
    }

    /// Validate a prepared host update's expected `(channels, latency)` snapshot.
    #[inline]
    #[must_use]
    pub const fn matches_expected_snapshot(
        current_channels: usize,
        current_latency: usize,
        expected_output_channels: usize,
        expected_latency_samples: usize,
    ) -> bool {
        current_channels == expected_output_channels && current_latency == expected_latency_samples
    }

    /// Plan and advance crossfade/silence transition state for `actual_frames` of output.
    ///
    /// Performs **zero heap allocations**.
    #[inline]
    pub fn plan_block(&mut self, actual_frames: usize, output_rate: u32) -> BlockPlan {
        if self.bypassed {
            return BlockPlan {
                bypassed: true,
                has_prev_host: false,
                through_silence: false,
                start_frames: 0,
                fade_frames: 0,
                retire_prev_host: false,
            };
        }
        let fade_frames = Self::fade_frames_for_rate(output_rate);
        match self.transition {
            HostTransitionState::Steady => BlockPlan {
                bypassed: false,
                has_prev_host: false,
                through_silence: false,
                start_frames: 0,
                fade_frames,
                retire_prev_host: false,
            },
            HostTransitionState::EqualRateCrossfade { emitted_frames } => {
                let next_frames = emitted_frames.saturating_add(actual_frames);
                let done = next_frames >= fade_frames;
                self.transition = if done {
                    HostTransitionState::Steady
                } else {
                    HostTransitionState::EqualRateCrossfade {
                        emitted_frames: next_frames,
                    }
                };
                BlockPlan {
                    bypassed: false,
                    has_prev_host: true,
                    through_silence: false,
                    start_frames: emitted_frames,
                    fade_frames,
                    retire_prev_host: done,
                }
            }
            HostTransitionState::SilenceTransition { emitted_frames } => {
                let next_frames = emitted_frames.saturating_add(actual_frames);
                let done = next_frames >= fade_frames;
                self.transition = if done {
                    HostTransitionState::Steady
                } else {
                    HostTransitionState::SilenceTransition {
                        emitted_frames: next_frames,
                    }
                };
                BlockPlan {
                    bypassed: false,
                    has_prev_host: true,
                    through_silence: true,
                    start_frames: emitted_frames,
                    fade_frames,
                    retire_prev_host: done,
                }
            }
        }
    }

    /// Pure, zero-allocation Mealy transition step.
    pub fn step(&mut self, input: ProcessingInput) -> StackEffects<ProcessingAction, 4> {
        let mut effects = StackEffects::new();
        match input {
            ProcessingInput::SetBypass(bypass) => {
                if bypass && self.transition.is_active() {
                    self.transition = HostTransitionState::Steady;
                    effects.push(ProcessingAction::RetirePrevHost);
                }
                self.bypassed = bypass;
            }
            ProcessingInput::SetPlaybackVolume(volume) => {
                if volume.is_finite() && (0.0..=1.0).contains(&volume) {
                    let db = if volume > 0.0 {
                        (20.0 * volume.log10()).max(-80.0)
                    } else {
                        -80.0
                    };
                    self.playback_volume_db = db;
                    effects.push(ProcessingAction::ApplyPlaybackVolumeDb(db));
                } else {
                    effects.push(ProcessingAction::InvalidPlaybackVolume);
                }
            }
            ProcessingInput::CommitHostTransition {
                new_channels,
                old_output_rate,
                new_output_rate,
                new_latency_samples,
                new_plugin_count,
                can_transition,
            } => {
                if self.transition.is_active() {
                    effects.push(ProcessingAction::RetirePrevHost);
                }
                self.transition = if can_transition {
                    if old_output_rate == new_output_rate {
                        HostTransitionState::EqualRateCrossfade { emitted_frames: 0 }
                    } else {
                        HostTransitionState::SilenceTransition { emitted_frames: 0 }
                    }
                } else {
                    HostTransitionState::Steady
                };
                self.channels = new_channels;
                self.output_sample_rate = new_output_rate;
                self.expected_latency_samples = new_latency_samples;
                self.active_plugin_count = new_plugin_count;
                self.committed_host_epoch = self.committed_host_epoch.wrapping_add(1);
            }
            ProcessingInput::ParameterUpdated {
                new_channels,
                new_output_rate,
                new_latency_samples,
            } => {
                if new_channels != self.channels && self.transition.is_active() {
                    self.transition = HostTransitionState::Steady;
                    effects.push(ProcessingAction::RetirePrevHost);
                }
                self.channels = new_channels;
                self.output_sample_rate = new_output_rate;
                self.expected_latency_samples = new_latency_samples;
            }
            ProcessingInput::Reset => {
                match &mut self.transition {
                    HostTransitionState::EqualRateCrossfade { emitted_frames }
                    | HostTransitionState::SilenceTransition { emitted_frames } => {
                        *emitted_frames = 0;
                    }
                    HostTransitionState::Steady => {}
                }
                effects.push(ProcessingAction::ResetHostsAndDelays);
            }
            ProcessingInput::NoteRetirementFlushed { remaining_pending } => {
                self.pending_retirements = remaining_pending;
            }
            ProcessingInput::NoteRetirementQueued { total_pending } => {
                self.pending_retirements = total_pending;
                if total_pending > MAX_PENDING_RETIREMENTS {
                    self.retirement_overflowed = true;
                    effects.push(ProcessingAction::SignalRetirementOverflow);
                }
            }
        }
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn convex_crossfade_and_silence_transition_complete_and_retire_without_allocating() {
        let mut k = ProcessingKernel::new(2, 48_000);
        let eff = k.step(ProcessingInput::SetPlaybackVolume(0.5));
        assert!(matches!(
            eff.as_slice(),
            [ProcessingAction::ApplyPlaybackVolumeDb(db)] if (*db + 6.0206).abs() < 0.01
        ));

        k.step(ProcessingInput::CommitHostTransition {
            new_channels: 2,
            old_output_rate: 48_000,
            new_output_rate: 48_000,
            new_latency_samples: 0,
            new_plugin_count: 1,
            can_transition: true,
        });
        assert_eq!(
            k.transition,
            HostTransitionState::EqualRateCrossfade { emitted_frames: 0 }
        );
        assert_eq!(k.committed_host_epoch, 1);

        // 50ms at 48kHz = 2400 frames.
        sotf_plugins::assert_no_allocs("ProcessingKernel::plan_block + step", || {
            let p1 = k.plan_block(1200, 48_000);
            assert!(p1.has_prev_host && !p1.retire_prev_host);
            let (old0, new0) = p1.frame_gains(0);
            assert!((old0 - 1.0).abs() < 1e-6 && new0.abs() < 1e-6);

            let p2 = k.plan_block(1200, 48_000);
            assert!(p2.retire_prev_host);
            assert_eq!(k.transition, HostTransitionState::Steady);
        });
    }

    #[test]
    fn rate_change_selects_silence_transition_and_bypass_retires_active_prev_host() {
        let mut k = ProcessingKernel::new(2, 48_000);
        k.step(ProcessingInput::CommitHostTransition {
            new_channels: 2,
            old_output_rate: 48_000,
            new_output_rate: 96_000,
            new_latency_samples: 0,
            new_plugin_count: 1,
            can_transition: true,
        });
        assert_eq!(
            k.transition,
            HostTransitionState::SilenceTransition { emitted_frames: 0 }
        );
        let p = k.plan_block(100, 96_000);
        assert!(p.through_silence);
        // At alpha = 0 -> old_gain = 1, new_gain = 0; at midpoint alpha = 0.5 -> (0, 0).
        assert_eq!(p.frame_gains(0), (1.0, 0.0));
        assert_eq!(p.frame_gains(p.fade_frames / 2), (0.0, 0.0));

        let eff = k.step(ProcessingInput::SetBypass(true));
        assert_eq!(eff.as_slice(), [ProcessingAction::RetirePrevHost]);
        assert_eq!(k.transition, HostTransitionState::Steady);
    }
}

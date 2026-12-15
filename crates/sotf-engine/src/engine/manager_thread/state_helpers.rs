// Lock-free helpers for mutating the shared AudioEngineState snapshot.

use super::super::AudioEngineState;
use arc_swap::ArcSwap;
use std::sync::Arc;

/// Mutate the current state snapshot in-place.
///
/// Uses `Arc::make_mut` so the inner `AudioEngineState` is only cloned when
/// other readers still hold a reference to the previous `Arc`. This avoids the
/// unconditional full-state copy that the previous `(**state.load()).clone()`
/// pattern performed on every error path.
pub(super) fn update_engine_state<F>(state: &Arc<ArcSwap<AudioEngineState>>, f: F)
where
    F: FnOnce(&mut AudioEngineState),
{
    let mut current = state.load_full();
    f(Arc::make_mut(&mut current));
    state.store(current);
}

/// Compute the effective playback output sample rate given bypass state.
/// When bypassed, processing forwards the input sample rate directly.
#[cfg(test)]
#[inline]
pub(super) fn effective_output_sample_rate(
    input_sample_rate: u32,
    host_output_sample_rate: u32,
    bypassed: bool,
) -> u32 {
    if bypassed {
        input_sample_rate
    } else {
        host_output_sample_rate
    }
}

/// Compute the effective playback channel count clamped to hardware capacity.
#[cfg(test)]
#[inline]
pub(super) fn effective_playback_channels(
    host_output_channels: usize,
    max_output_channels: usize,
) -> usize {
    if max_output_channels > 0 {
        host_output_channels.min(max_output_channels)
    } else {
        host_output_channels
    }
}

/// Single invariant for synchronizing playback output format after any topology,
/// parameter, or bypass change. Always calls `adopt_output_generation` on success
/// and transitions cleanly to `Stopped` with reset meters on reconfigure failure.
#[cfg(test)]
#[allow(dead_code)]
pub(super) fn sync_playback_output(
    playback: &super::super::PlaybackThread,
    new_state: &mut AudioEngineState,
    input_sample_rate: u32,
    max_output_channels: usize,
    new_host_channels: usize,
    new_host_sample_rate: u32,
    new_bypassed: bool,
) -> Result<(), String> {
    let prev_rate = effective_output_sample_rate(
        input_sample_rate,
        new_state.sample_rate,
        new_state.processing_bypassed,
    );
    let target_rate =
        effective_output_sample_rate(input_sample_rate, new_host_sample_rate, new_bypassed);
    let target_channels = effective_playback_channels(new_host_channels, max_output_channels);

    new_state.num_channels = new_host_channels;
    new_state.sample_rate = new_host_sample_rate;
    new_state.processing_bypassed = new_bypassed;

    if target_rate > 0
        && target_channels > 0
        && (target_rate != prev_rate || target_channels != new_state.playback_channels)
    {
        match playback.reconfigure(target_rate, target_channels) {
            Ok(actual) => {
                super::thread_event_visitor::adopt_output_generation(
                    new_state,
                    actual.output_generation,
                );
                new_state.playback_channels = actual.channels;
                if !new_bypassed {
                    new_state.sample_rate = actual.sample_rate;
                }
            }
            Err(error) => {
                new_state.playback_state = crate::PlaybackState::Stopped;
                new_state.seeking = false;
                new_state.seeking_since = None;
                super::thread_event_visitor::reset_output_meter(new_state);
                new_state.last_error = Some(error.clone());
                return Err(error);
            }
        }
    }
    Ok(())
}

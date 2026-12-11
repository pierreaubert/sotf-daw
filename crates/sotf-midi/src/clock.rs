//! MIDI Clock transport and tick scheduling helpers.

/// MIDI Clock pulses per quarter note, per the MIDI spec.
pub const MIDI_CLOCK_PPQ: u32 = 24;
pub const MIDI_CLOCK_TICK: u8 = 0xF8;
pub const MIDI_CLOCK_START: u8 = 0xFA;
pub const MIDI_CLOCK_CONTINUE: u8 = 0xFB;
pub const MIDI_CLOCK_STOP: u8 = 0xFC;

/// Return the clock tick interval in samples for `bpm` and `ppq`.
#[must_use]
pub fn clock_tick_interval_samples(bpm: f64, sample_rate: u32, ppq: u32) -> Option<f64> {
    if !bpm.is_finite() || bpm <= 0.0 || sample_rate == 0 || ppq == 0 {
        return None;
    }
    Some((60.0 * f64::from(sample_rate)) / (bpm * f64::from(ppq)))
}

/// Compute sample offsets in a processing block where MIDI Clock ticks should be emitted.
///
/// `block_start_sample` is absolute transport time in samples; returned offsets are
/// relative to the start of the block.
#[must_use]
pub fn schedule_clock_ticks_for_block(
    bpm: f64,
    sample_rate: u32,
    ppq: u32,
    block_start_sample: u64,
    block_frames: usize,
) -> Vec<usize> {
    let Some(interval) = clock_tick_interval_samples(bpm, sample_rate, ppq) else {
        return Vec::new();
    };
    if block_frames == 0 || !interval.is_finite() || interval <= 0.0 {
        return Vec::new();
    }

    let block_start = block_start_sample as f64;
    let block_end = block_start + block_frames as f64;
    let first_tick_index = (block_start / interval).ceil();
    if !first_tick_index.is_finite() || first_tick_index < 0.0 || first_tick_index > u64::MAX as f64
    {
        return Vec::new();
    }

    let mut tick_index = first_tick_index as u64;
    // Cap output to at most one tick per sample (plus slack) so extreme BPMs
    // or precision loss at huge transport positions can never infinite-loop/OOM.
    let max_ticks = block_frames.saturating_add(1);
    let mut offsets = Vec::new();
    let mut prev_tick = -1.0_f64;

    while offsets.len() < max_ticks {
        let tick = (tick_index as f64) * interval;
        if !tick.is_finite() || tick >= block_end || tick <= prev_tick {
            break;
        }
        prev_tick = tick;
        if tick >= block_start {
            let offset = (tick - block_start).floor() as usize;
            if offset < block_frames {
                offsets.push(offset);
            }
        }
        let Some(next_index) = tick_index.checked_add(1) else {
            break;
        };
        tick_index = next_index;
    }

    offsets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_interval_uses_bpm_ppq_and_sample_rate() {
        assert_eq!(
            clock_tick_interval_samples(120.0, 48_000, MIDI_CLOCK_PPQ),
            Some(1_000.0)
        );
        assert!(clock_tick_interval_samples(0.0, 48_000, MIDI_CLOCK_PPQ).is_none());
        assert!(clock_tick_interval_samples(120.0, 48_000, 0).is_none());
    }

    #[test]
    fn clock_scheduler_returns_block_relative_tick_offsets() {
        let offsets = schedule_clock_ticks_for_block(120.0, 48_000, MIDI_CLOCK_PPQ, 0, 2_100);
        assert_eq!(offsets, vec![0, 1_000, 2_000]);

        let offsets = schedule_clock_ticks_for_block(120.0, 48_000, MIDI_CLOCK_PPQ, 2_100, 1_000);
        assert_eq!(offsets, vec![900]);
    }

    #[test]
    fn clock_scheduler_never_infinite_loops_on_extreme_bpm_or_position() {
        let offsets = schedule_clock_ticks_for_block(1e18, 48_000, MIDI_CLOCK_PPQ, 1_000, 512);
        assert!(offsets.len() <= 513);

        let offsets =
            schedule_clock_ticks_for_block(120.0, 48_000, MIDI_CLOCK_PPQ, u64::MAX - 100, 512);
        assert!(offsets.len() <= 513);
    }

    #[test]
    fn clock_scheduler_never_drops_ticks_on_non_integer_interval() {
        // 127 BPM @ 48 kHz, 24 PPQ => interval ≈ 944.88189 samples
        let mut total_ticks = 0usize;
        let block = 256usize;
        for b in 0..1000u64 {
            let offsets = schedule_clock_ticks_for_block(
                127.0,
                48_000,
                MIDI_CLOCK_PPQ,
                b * block as u64,
                block,
            );
            total_ticks += offsets.len();
        }
        let interval = clock_tick_interval_samples(127.0, 48_000, MIDI_CLOCK_PPQ).unwrap();
        let expected = ((1000 * block) as f64 / interval).ceil() as usize;
        assert_eq!(total_ticks, expected);
    }
}

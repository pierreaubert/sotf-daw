use super::ticks::ticks_to_samples_f64;
use super::types::ParsedTrack;
use super::types::TempoEvent;

#[derive(Debug, Clone)]
pub(super) struct TempoMap {
    pub(super) events: Vec<TempoEvent>,
    /// Precomputed cumulative elapsed tick-microseconds at each tempo event
    /// (`sum_i (tick_{i+1} - tick_i) * us_per_beat_i`), enabling O(log T) lookup.
    cumulative_tick_us: Vec<f64>,
}

impl TempoMap {
    pub(super) const DEFAULT_US_PER_BEAT: u32 = 500_000;

    pub(super) fn from_tracks(tracks: &[ParsedTrack]) -> Self {
        let mut events = vec![TempoEvent {
            tick: 0,
            microseconds_per_beat: Self::DEFAULT_US_PER_BEAT,
        }];
        events.extend(tracks.iter().flat_map(|track| track.tempos.iter().copied()));
        events.sort_by_key(|event| event.tick);

        let mut deduped: Vec<TempoEvent> = Vec::with_capacity(events.len());
        for event in events {
            if let Some(last) = deduped.last_mut()
                && last.tick == event.tick
            {
                *last = event;
                continue;
            }
            deduped.push(event);
        }

        let mut cumulative_tick_us = Vec::with_capacity(deduped.len());
        let mut acc = 0.0_f64;
        let mut last_tick = 0_u64;
        let mut tempo_us = f64::from(Self::DEFAULT_US_PER_BEAT);
        for event in &deduped {
            if event.tick > last_tick {
                acc += (event.tick - last_tick) as f64 * tempo_us;
            }
            cumulative_tick_us.push(acc);
            last_tick = event.tick;
            tempo_us = f64::from(event.microseconds_per_beat);
        }

        Self {
            events: deduped,
            cumulative_tick_us,
        }
    }

    pub(super) fn samples_for_tick(&self, tick: u64, ticks_per_beat: f64, sample_rate: u32) -> u64 {
        // Find the last tempo event with event.tick <= tick via O(log T) binary search.
        let idx = self
            .events
            .partition_point(|event| event.tick <= tick)
            .saturating_sub(1);
        let event = self.events[idx];
        let mut total_tick_us = self.cumulative_tick_us[idx];
        if tick > event.tick {
            total_tick_us += (tick - event.tick) as f64 * f64::from(event.microseconds_per_beat);
        }
        let samples = (total_tick_us / 1_000_000.0) * f64::from(sample_rate) / ticks_per_beat;
        let _ = ticks_to_samples_f64;
        samples as u64
    }
}

// ============================================================================
// TimelineProcessor — Wraps a Timeline to produce AudioFrames for the engine
// ============================================================================
//
// This bridges the Timeline (which processes blocks of audio internally) with
// the engine's AudioFrame-based pipeline. It can be used:
// 1. As a direct audio source (replacing the decoder thread)
// 2. With the offline renderer for timeline bounce
// 3. For real-time playback via a dedicated thread

use super::timeline::Timeline;
use crate::engine::AudioFrame;

/// Wraps a Timeline and generates `AudioFrames` for consumption by the engine.
///
/// The processor manages the Timeline's transport and produces frames
/// on demand, suitable for both real-time and offline processing.
pub struct TimelineProcessor {
    /// The timeline being processed
    pub timeline: Timeline,
    /// Pre-allocated output buffer
    output_buf: Vec<f32>,
}

impl TimelineProcessor {
    pub fn new(timeline: Timeline) -> Self {
        let buf_size = timeline.frame_size * timeline.output_channels;
        Self {
            timeline,
            output_buf: vec![0.0; buf_size],
        }
    }

    /// Process one block and return it as an `AudioFrame`.
    ///
    /// Returns None if the transport is not playing or has reached the end.
    pub fn next_frame(&mut self) -> Result<Option<AudioFrame>, String> {
        let mut frame = AudioFrame {
            data: Vec::with_capacity(self.timeline.frame_size * self.timeline.output_channels),
            num_frames: 0,
            num_channels: self.timeline.output_channels,
            sample_rate: self.timeline.transport.sample_rate,
        };
        if self.next_frame_into(&mut frame)? {
            Ok(Some(frame))
        } else {
            Ok(None)
        }
    }

    /// Process one block into a caller-owned frame buffer.
    ///
    /// Returns `Ok(false)` when the transport is not playing or has reached the
    /// end. Reusing the same `AudioFrame` across calls keeps its data allocation
    /// hot for offline rendering or direct engine integration.
    pub fn next_frame_into(&mut self, frame: &mut AudioFrame) -> Result<bool, String> {
        if !self.timeline.transport.playing || self.is_finished() {
            return Ok(false);
        }

        let nf = self.timeline.frame_size;
        let ch = self.timeline.output_channels;
        let total = nf * ch;

        if self.output_buf.len() < total {
            self.output_buf.resize(total, 0.0);
        }

        let frames = self.timeline.process(&mut self.output_buf[..total])?;
        let samples = frames * ch;

        if frame.data.len() < samples {
            frame.data.resize(samples, 0.0);
        } else {
            frame.data.truncate(samples);
        }
        frame.data[..samples].copy_from_slice(&self.output_buf[..samples]);
        frame.num_frames = frames;
        frame.num_channels = ch;
        frame.sample_rate = self.timeline.transport.sample_rate;

        Ok(true)
    }

    /// Process the entire timeline and collect all frames.
    /// Useful for offline bounce.
    pub fn render_all(&mut self) -> Result<Vec<f32>, String> {
        self.timeline.seek(0);
        self.timeline.transport.play();

        let capacity = self
            .timeline
            .duration_samples()
            .saturating_mul(self.timeline.output_channels as u64)
            .min(usize::MAX as u64) as usize;
        let mut all_samples = Vec::with_capacity(capacity);
        let mut frame = AudioFrame {
            data: Vec::with_capacity(self.timeline.frame_size * self.timeline.output_channels),
            num_frames: 0,
            num_channels: self.timeline.output_channels,
            sample_rate: self.timeline.transport.sample_rate,
        };
        while self.next_frame_into(&mut frame)? {
            all_samples.extend_from_slice(&frame.data);
        }
        Ok(all_samples)
    }

    /// Render the timeline to a WAV file.
    pub fn render_to_file(&mut self, path: &std::path::Path) -> Result<(), String> {
        let sr = self.timeline.transport.sample_rate;
        let ch = self.timeline.output_channels;

        let spec = hound::WavSpec {
            channels: ch as u16,
            sample_rate: sr,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };

        let mut writer = hound::WavWriter::create(path, spec)
            .map_err(|e| format!("Failed to create file: {e}"))?;

        self.timeline.seek(0);
        self.timeline.transport.play();

        let mut frame = AudioFrame {
            data: Vec::with_capacity(self.timeline.frame_size * self.timeline.output_channels),
            num_frames: 0,
            num_channels: self.timeline.output_channels,
            sample_rate: self.timeline.transport.sample_rate,
        };
        while self.next_frame_into(&mut frame)? {
            for &s in &frame.data {
                writer
                    .write_sample(s.clamp(-1.0f32, 1.0))
                    .map_err(|e| format!("Write error: {e}"))?;
            }
        }

        writer
            .finalize()
            .map_err(|e| format!("Finalize error: {e}"))?;
        Ok(())
    }

    /// Get the current transport position.
    pub fn position_samples(&self) -> u64 {
        self.timeline.transport.position_samples
    }

    /// Check if playback has finished.
    pub fn is_finished(&self) -> bool {
        let duration = self.timeline.duration_samples();
        if duration == 0 {
            return true;
        }
        if self.timeline.transport.loop_range.is_some() {
            return false; // Looping never finishes
        }
        self.timeline.transport.position_samples >= duration
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::clip::{Clip, Region};
    use crate::timeline::track::Track;

    fn create_dc_wav(path: &std::path::Path, sr: u32, ch: u16, frames: usize, dc: f32) {
        let spec = hound::WavSpec {
            channels: ch,
            sample_rate: sr,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for _ in 0..frames {
            for _ in 0..ch {
                w.write_sample(dc).unwrap();
            }
        }
        w.finalize().unwrap();
    }

    #[test]
    fn test_timeline_processor_renders_to_file() {
        let dir = std::env::temp_dir().join("sotf_test_tl_processor");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.wav");
        let out = dir.join("out.wav");
        create_dc_wav(&src, 48000, 1, 4800, 0.7);

        let mut tl = Timeline::new(1, 48000, 1024);
        let mut track = Track::new("T1", 1, 48000);
        track.add_region(Region::new(Clip::from_file(&src, 4800), 0));
        tl.add_track(track);
        tl.build().unwrap();

        let mut proc = TimelineProcessor::new(tl);
        proc.render_to_file(&out).unwrap();

        // Verify output
        let reader = hound::WavReader::open(&out).unwrap();
        assert_eq!(reader.spec().sample_rate, 48000);
        let samples: Vec<f32> = reader.into_samples::<f32>().map(|s| s.unwrap()).collect();
        assert!(samples.len() >= 4800);
        // Check DC value (skip first sample for decoder warmup)
        for &s in &samples[1..4800] {
            assert!((s - 0.7).abs() < 0.02, "Expected ~0.7, got {s}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_timeline_processor_render_all() {
        let dir = std::env::temp_dir().join("sotf_test_tl_render_all");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.wav");
        create_dc_wav(&src, 48000, 1, 2048, 0.4);

        let mut tl = Timeline::new(1, 48000, 1024);
        let mut track = Track::new("T1", 1, 48000);
        track.add_region(Region::new(Clip::from_file(&src, 2048), 0));
        tl.add_track(track);
        tl.build().unwrap();

        let mut proc = TimelineProcessor::new(tl);
        let samples = proc.render_all().unwrap();

        assert!(samples.len() >= 2048);
        assert!(proc.is_finished());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn next_frame_into_reuses_frame_allocation() {
        let dir = std::env::temp_dir().join("sotf_test_tl_next_frame_into");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.wav");
        create_dc_wav(&src, 48000, 1, 2048, 0.4);

        let mut tl = Timeline::new(1, 48000, 1024);
        let mut track = Track::new("T1", 1, 48000);
        track.add_region(Region::new(Clip::from_file(&src, 2048), 0));
        tl.add_track(track);
        tl.build().unwrap();
        tl.transport.play();

        let mut proc = TimelineProcessor::new(tl);
        let mut frame = AudioFrame {
            data: Vec::with_capacity(1024),
            num_frames: 0,
            num_channels: 1,
            sample_rate: 48000,
        };

        assert!(proc.next_frame_into(&mut frame).unwrap());
        let ptr = frame.data.as_ptr();
        assert!(proc.next_frame_into(&mut frame).unwrap());

        assert_eq!(frame.data.as_ptr(), ptr);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_timeline_processor_not_playing() {
        let tl = Timeline::new(2, 48000, 1024);
        let mut proc = TimelineProcessor::new(tl);
        // Not playing → returns None
        let frame = proc.next_frame().unwrap();
        assert!(frame.is_none());
    }

    #[test]
    fn test_empty_timeline_terminates_and_render_all_resets_state() {
        // 1. Empty timeline (duration == 0) must terminate immediately instead of infinite-looping.
        let mut empty_tl = Timeline::new(2, 48_000, 256);
        empty_tl.transport.play();
        let mut proc = TimelineProcessor::new(empty_tl);
        assert!(proc.is_finished());

        let mut frame = AudioFrame {
            data: Vec::with_capacity(256 * 2),
            num_frames: 0,
            num_channels: 2,
            sample_rate: 48_000,
        };
        assert!(
            !proc.next_frame_into(&mut frame).unwrap(),
            "empty timeline (duration == 0) must return Ok(false) from next_frame_into"
        );
        // Safe to call render_all() once next_frame_into terminates on empty timelines.
        let rendered = proc.render_all().unwrap();
        assert!(rendered.is_empty());

        // 2. render_all() must call timeline.seek(0) (not just transport.seek(0)) so path
        //    delays / decoders / plugin state from prior playback do not leak into the bounce.
        let dir = std::env::temp_dir().join("sotf_test_tl_render_all_reset");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("dc.wav");
        create_dc_wav(&src, 48_000, 1, 256, 0.8);

        let mut tl = Timeline::new(1, 48_000, 64);
        let mut t1 = Track::new("T1", 1, 48_000);
        t1.add_region(Region::new(Clip::from_file(&src, 256), 0));
        tl.add_track(t1);
        // Add a second track with 4-frame latency so T1 gets a 4-frame PathDelay.
        struct LatencyOnly(usize);
        impl sotf_plugins::Plugin for LatencyOnly {
            fn info(&self) -> sotf_plugins::PluginInfo {
                sotf_plugins::PluginInfo::new("LatencyOnly", "1", "Test")
            }
            fn input_channels(&self) -> usize {
                1
            }
            fn output_channels(&self) -> usize {
                1
            }
            fn parameters(&self) -> Vec<sotf_plugins::Parameter> {
                Vec::new()
            }
            fn set_parameter(
                &mut self,
                _: sotf_plugins::ParameterId,
                _: sotf_plugins::ParameterValue,
            ) -> Result<(), String> {
                Err("none".to_owned())
            }
            fn get_parameter(
                &self,
                _: &sotf_plugins::ParameterId,
            ) -> Option<sotf_plugins::ParameterValue> {
                None
            }
            fn latency_samples(&self) -> usize {
                self.0
            }
            fn process(
                &mut self,
                _: &[f32],
                output: &mut [f32],
                ctx: &sotf_plugins::ProcessContext,
            ) -> Result<usize, String> {
                output[..ctx.num_frames].fill(0.0);
                Ok(ctx.num_frames)
            }
        }
        let mut t2 = Track::new("T2", 1, 48_000);
        t2.chain.add_plugin(Box::new(LatencyOnly(4))).unwrap();
        tl.add_track(t2);
        tl.build().unwrap();

        let mut proc = TimelineProcessor::new(tl);
        let first_bounce = proc.render_all().unwrap();
        let second_bounce = proc.render_all().unwrap();
        assert_eq!(
            &first_bounce[..4],
            &[0.0, 0.0, 0.0, 0.0],
            "first bounce starts with 4 frames of delay silence"
        );
        assert_eq!(
            &second_bounce[..4],
            &[0.0, 0.0, 0.0, 0.0],
            "second render_all must reset path delays via timeline.seek(0)"
        );
        assert_eq!(first_bounce, second_bounce);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

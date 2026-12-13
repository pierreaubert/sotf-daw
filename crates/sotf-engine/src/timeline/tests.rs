#![allow(clippy::module_inception, clippy::needless_range_loop)]
// ============================================================================
// Timeline integration tests
// ============================================================================

#[cfg(test)]
mod tests {
    use crate::decoder::source::AudioSource;
    use crate::timeline::clip::{Clip, Region};
    use crate::timeline::timeline::Timeline;
    use crate::timeline::track::Track;
    use std::path::Path;

    /// Create a test WAV file with a constant DC value per channel.
    fn create_dc_wav(
        path: &Path,
        sample_rate: u32,
        channels: u16,
        num_frames: usize,
        dc: f32,
    ) -> hound::Result<()> {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(path, spec)?;
        for _ in 0..num_frames {
            for _ in 0..channels {
                writer.write_sample(dc)?;
            }
        }
        writer.finalize()
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sotf_timeline_test_{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_single_track_playback() {
        let dir = temp_dir("single_track");
        let wav_path = dir.join("dc.wav");
        let sr = 48000;
        let ch = 2;
        let frames = 4800;
        let dc = 0.5;
        create_dc_wav(&wav_path, sr, ch, frames, dc).unwrap();

        let mut timeline = Timeline::new(ch as usize, sr, 1024);

        let mut track = Track::new("Track 1", ch as usize, sr);
        let clip = Clip::from_file(&wav_path, frames as u64);
        track.add_region(Region::new(clip, 0));
        timeline.add_track(track);

        timeline.build().unwrap();
        timeline.transport.play();

        // Process enough blocks to cover the clip
        let mut all_output = Vec::new();
        let blocks_needed = frames.div_ceil(1024);
        for _ in 0..blocks_needed {
            let mut output = vec![0.0f32; 1024 * ch as usize];
            timeline.process(&mut output).unwrap();
            all_output.extend_from_slice(&output);
        }

        // Check that output contains the DC value (within tolerance for decoder precision)
        let check_start = ch as usize; // skip first frame (decoder warmup)
        let check_end = frames * ch as usize;
        for i in check_start..check_end.min(all_output.len()) {
            assert!(
                (all_output[i] - dc).abs() < 0.01,
                "Sample {i}: expected ~{dc}, got {}",
                all_output[i]
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_multi_track_mixing() {
        let dir = temp_dir("multi_track");
        let wav1 = dir.join("track1.wav");
        let wav2 = dir.join("track2.wav");
        let sr = 48000;
        let ch: u16 = 1;
        let frames = 2048;
        create_dc_wav(&wav1, sr, ch, frames, 0.3).unwrap();
        create_dc_wav(&wav2, sr, ch, frames, 0.4).unwrap();

        let mut timeline = Timeline::new(ch as usize, sr, 1024);

        let mut t1 = Track::new("T1", ch as usize, sr);
        t1.add_region(Region::new(Clip::from_file(&wav1, frames as u64), 0));
        timeline.add_track(t1);

        let mut t2 = Track::new("T2", ch as usize, sr);
        t2.add_region(Region::new(Clip::from_file(&wav2, frames as u64), 0));
        timeline.add_track(t2);

        timeline.build().unwrap();
        timeline.transport.play();

        let mut output = vec![0.0f32; 1024];
        timeline.process(&mut output).unwrap();

        // Output should be sum of both tracks: 0.3 + 0.4 = 0.7
        let check_start = 1;
        for i in check_start..1024 {
            assert!(
                (output[i] - 0.7).abs() < 0.02,
                "Sample {i}: expected ~0.7, got {}",
                output[i]
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_mute_track() {
        let dir = temp_dir("mute");
        let wav = dir.join("audio.wav");
        let sr = 48000;
        create_dc_wav(&wav, sr, 1, 2048, 1.0).unwrap();

        let mut timeline = Timeline::new(1, sr, 1024);

        let mut track = Track::new("Muted", 1, sr);
        track.muted = true;
        track.add_region(Region::new(Clip::from_file(&wav, 2048), 0));
        timeline.add_track(track);

        timeline.build().unwrap();
        timeline.transport.play();

        let mut output = vec![0.0f32; 1024];
        timeline.process(&mut output).unwrap();

        // Muted track should produce silence
        for (i, &s) in output.iter().enumerate() {
            assert!(
                s.abs() < 1e-6,
                "Sample {i}: muted track should be silent, got {s}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_solo_track() {
        let dir = temp_dir("solo");
        let wav1 = dir.join("t1.wav");
        let wav2 = dir.join("t2.wav");
        let sr = 48000;
        create_dc_wav(&wav1, sr, 1, 2048, 0.5).unwrap();
        create_dc_wav(&wav2, sr, 1, 2048, 0.8).unwrap();

        let mut timeline = Timeline::new(1, sr, 1024);

        let mut t1 = Track::new("T1", 1, sr);
        t1.solo = true; // Only T1 should be heard
        t1.add_region(Region::new(Clip::from_file(&wav1, 2048), 0));
        timeline.add_track(t1);

        let mut t2 = Track::new("T2", 1, sr);
        t2.add_region(Region::new(Clip::from_file(&wav2, 2048), 0));
        timeline.add_track(t2);

        timeline.build().unwrap();
        timeline.transport.play();

        let mut output = vec![0.0f32; 1024];
        timeline.process(&mut output).unwrap();

        // Only T1 (0.5) should be heard, T2 (0.8) silenced by solo
        for i in 1..1024 {
            assert!(
                (output[i] - 0.5).abs() < 0.02,
                "Sample {i}: solo should play only T1 (0.5), got {}",
                output[i]
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_clip_offset_on_timeline() {
        // Place a clip starting at sample 1024 (not at 0)
        let dir = temp_dir("offset");
        let wav = dir.join("audio.wav");
        let sr = 48000;
        create_dc_wav(&wav, sr, 1, 2048, 0.9).unwrap();

        let mut timeline = Timeline::new(1, sr, 1024);

        let mut track = Track::new("T1", 1, sr);
        track.add_region(Region::new(Clip::from_file(&wav, 2048), 1024));
        timeline.add_track(track);

        timeline.build().unwrap();
        timeline.transport.play();

        // First block (0..1024): clip hasn't started yet → silence
        let mut output1 = vec![0.0f32; 1024];
        timeline.process(&mut output1).unwrap();
        for (i, &s) in output1.iter().enumerate() {
            assert!(
                s.abs() < 1e-6,
                "Block 1, sample {i}: should be silent, got {s}"
            );
        }

        // Second block (1024..2048): clip is playing → DC
        let mut output2 = vec![0.0f32; 1024];
        timeline.process(&mut output2).unwrap();
        for i in 1..1024 {
            assert!(
                (output2[i] - 0.9).abs() < 0.02,
                "Block 2, sample {i}: expected ~0.9, got {}",
                output2[i]
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_clip_fade_in() {
        let dir = temp_dir("fade_in");
        let wav = dir.join("audio.wav");
        let sr = 48000;
        let frames = 4800;
        create_dc_wav(&wav, sr, 1, frames, 1.0).unwrap();

        let block_size = 1024;
        let mut timeline = Timeline::new(1, sr, block_size);

        let mut track = Track::new("T1", 1, sr);
        let mut clip = Clip::from_file(&wav, frames as u64);
        clip.fade_in_samples = 2400; // Fade-in over first half
        track.add_region(Region::new(clip, 0));
        timeline.add_track(track);

        timeline.build().unwrap();
        timeline.transport.play();

        // Process enough blocks and collect all output
        let mut all_output = Vec::new();
        let blocks_needed = frames.div_ceil(block_size);
        for _ in 0..blocks_needed {
            let mut output = vec![0.0f32; block_size];
            timeline.process(&mut output).unwrap();
            all_output.extend_from_slice(&output);
        }

        // First sample should be near 0 (fade start)
        assert!(all_output[0].abs() < 0.01, "Fade start should be ~0");
        // Midpoint of fade (sample 1200): ~0.5
        assert!(
            (all_output[1200] - 0.5).abs() < 0.05,
            "Fade midpoint should be ~0.5, got {}",
            all_output[1200]
        );
        // After fade (sample 2500): ~1.0
        assert!(
            (all_output[2500] - 1.0).abs() < 0.02,
            "After fade should be ~1.0, got {}",
            all_output[2500]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_transport_loop_with_timeline() {
        let dir = temp_dir("loop");
        let wav = dir.join("audio.wav");
        let sr = 48000;
        create_dc_wav(&wav, sr, 1, 4096, 0.6).unwrap();

        let mut timeline = Timeline::new(1, sr, 1024);

        let mut track = Track::new("T1", 1, sr);
        track.add_region(Region::new(Clip::from_file(&wav, 4096), 0));
        timeline.add_track(track);

        timeline.build().unwrap();
        timeline.transport.play();
        timeline.transport.set_loop(Some((0, 2048))); // Loop first 2048 samples

        // Process 3 blocks (3072 samples), which should loop back
        for _ in 0..3 {
            let mut output = vec![0.0f32; 1024];
            timeline.process(&mut output).unwrap();
        }

        // After 3 blocks of 1024 with loop at 2048:
        // Block 0: pos 0→1024
        // Block 1: pos 1024→2048
        // Block 2: pos wraps to 0→1024 (loop)
        assert_eq!(timeline.transport.position_samples, 1024);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_timeline_duration() {
        let mut timeline = Timeline::new(2, 48000, 1024);

        let mut t1 = Track::new("T1", 2, 48000);
        t1.add_region(Region::new(Clip::new(AudioSource::Driver, 48000), 0));
        timeline.add_track(t1);

        let mut t2 = Track::new("T2", 2, 48000);
        t2.add_region(Region::new(Clip::new(AudioSource::Driver, 24000), 48000));
        timeline.add_track(t2);

        // T1: [0, 48000), T2: [48000, 72000)
        assert_eq!(timeline.duration_samples(), 72000);
        assert!((timeline.duration_seconds() - 1.5).abs() < 1e-6);
    }

    struct MonoToStereoSplitPlugin {
        left_gain: f32,
        right_gain: f32,
    }

    impl sotf_plugins::Plugin for MonoToStereoSplitPlugin {
        fn info(&self) -> sotf_plugins::PluginInfo {
            sotf_plugins::PluginInfo::new("MonoToStereoSplit", "1", "Test")
        }
        fn input_channels(&self) -> usize {
            1
        }
        fn output_channels(&self) -> usize {
            2
        }
        fn parameters(&self) -> Vec<sotf_plugins::Parameter> {
            Vec::new()
        }
        fn set_parameter(
            &mut self,
            _: sotf_plugins::ParameterId,
            _: sotf_plugins::ParameterValue,
        ) -> Result<(), String> {
            Err("no params".to_owned())
        }
        fn get_parameter(
            &self,
            _: &sotf_plugins::ParameterId,
        ) -> Option<sotf_plugins::ParameterValue> {
            None
        }
        fn process(
            &mut self,
            input: &[f32],
            output: &mut [f32],
            context: &sotf_plugins::ProcessContext,
        ) -> Result<usize, String> {
            for f in 0..context.num_frames {
                let s = input[f];
                output[f * 2] = s * self.left_gain;
                output[f * 2 + 1] = s * self.right_gain;
            }
            Ok(context.num_frames)
        }
    }

    struct ZeroAudioLatencyPlugin {
        channels: usize,
        latency: usize,
    }

    impl sotf_plugins::Plugin for ZeroAudioLatencyPlugin {
        fn info(&self) -> sotf_plugins::PluginInfo {
            sotf_plugins::PluginInfo::new("LatencyStub", "1", "Test")
        }
        fn input_channels(&self) -> usize {
            self.channels
        }
        fn output_channels(&self) -> usize {
            self.channels
        }
        fn parameters(&self) -> Vec<sotf_plugins::Parameter> {
            Vec::new()
        }
        fn set_parameter(
            &mut self,
            _: sotf_plugins::ParameterId,
            _: sotf_plugins::ParameterValue,
        ) -> Result<(), String> {
            Err("no params".to_owned())
        }
        fn get_parameter(
            &self,
            _: &sotf_plugins::ParameterId,
        ) -> Option<sotf_plugins::ParameterValue> {
            None
        }
        fn latency_samples(&self) -> usize {
            self.latency
        }
        fn process(
            &mut self,
            _input: &[f32],
            output: &mut [f32],
            context: &sotf_plugins::ProcessContext,
        ) -> Result<usize, String> {
            output[..context.num_frames * self.channels].fill(0.0);
            Ok(context.num_frames)
        }
    }

    #[test]
    fn test_timeline_uses_track_chain_output_channels_and_sizes_track_buf() {
        let dir = temp_dir("chain_output_channels");
        let mono_wav = dir.join("mono.wav");
        let stereo_wav = dir.join("stereo.wav");
        let sr = 48_000;
        let frames = 256;
        create_dc_wav(&mono_wav, sr, 1, frames, 1.0).unwrap();
        create_dc_wav(&stereo_wav, sr, 2, frames, 0.5).unwrap();

        // 1. Mono audio track -> 1-to-2 chain plugin on a stereo timeline with active path delay.
        let mut tl = Timeline::new(2, sr, 64);
        let mut t1 = Track::new("MonoToStereo", 1, sr);
        t1.add_region(Region::new(Clip::from_file(&mono_wav, frames as u64), 0));
        t1.chain
            .add_plugin(Box::new(MonoToStereoSplitPlugin {
                left_gain: 0.8,
                right_gain: 0.2,
            }))
            .unwrap();
        tl.add_track(t1);

        // Second track adds 4 frames of latency so t1's PathDelay is exercised.
        let mut t_lat = Track::new("LatencyPeer", 2, sr);
        t_lat
            .chain
            .add_plugin(Box::new(ZeroAudioLatencyPlugin {
                channels: 2,
                latency: 4,
            }))
            .unwrap();
        tl.add_track(t_lat);

        tl.build().unwrap();
        tl.transport.play();

        let mut out = vec![0.0f32; 64 * 2];
        tl.process(&mut out).unwrap();
        // Frames 0..4 are delayed silence; frames 6..64 must be [0.8, 0.2] on L/R.
        for f in 6..64 {
            assert!(
                (out[f * 2] - 0.8).abs() < 1e-4 && (out[f * 2 + 1] - 0.2).abs() < 1e-4,
                "frame {f}: expected [0.8, 0.2], got [{}, {}]",
                out[f * 2],
                out[f * 2 + 1]
            );
        }

        // 2. Stereo track mixed into a mono master bus: track_buf must hold all 2*nf samples.
        let mut mono_tl = Timeline::new(1, sr, 64);
        let mut t_stereo = Track::new("StereoToMono", 2, sr);
        t_stereo.add_region(Region::new(Clip::from_file(&stereo_wav, frames as u64), 0));
        mono_tl.add_track(t_stereo);
        mono_tl.build().unwrap();
        mono_tl.transport.play();

        let mut mono_out = vec![0.0f32; 64];
        mono_tl.process(&mut mono_out).unwrap();
        // Second half of block (frames 32..64) was previously truncated to 0.0.
        for f in 1..64 {
            assert!(
                (mono_out[f] - 0.5).abs() < 1e-4,
                "mono frame {f}: expected 0.5, got {}",
                mono_out[f]
            );
        }

        // 3. MidiTrack with 1->2 plugin chain reports output_channels() == 2.
        let synth = Box::new(crate::timeline::midi_track::TestSynth::new(1, sr));
        let mut midi = crate::timeline::midi_track::MidiTrack::new("MidiSplit", synth, sr);
        midi.chain
            .add_plugin(Box::new(MonoToStereoSplitPlugin {
                left_gain: 0.8,
                right_gain: 0.2,
            }))
            .unwrap();
        midi.build().unwrap();
        assert_eq!(
            midi.output_channels(),
            2,
            "MidiTrack::output_channels() must reflect its plugin chain output channels"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

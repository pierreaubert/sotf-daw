#![allow(clippy::field_reassign_with_default)]
use cpal::traits::{DeviceTrait, StreamTrait};
use serde_json::json;
use sotf_audio::engine::{AudioEngine, EngineConfig, PluginConfig};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod common;

#[test]
fn test_gain_loopback_verification() {
    let Some(((out_device, out_config), (in_device, in_config))) =
        common::loopback_pair(2..=u16::MAX)
    else {
        return;
    };
    let sample_rate = f64::from(out_config.sample_rate());

    // Parameters
    let input_gain_db = -24.0;
    let plugin_gain_db = 6.0;

    // Generate Signal
    let duration_secs = 2.0;
    let num_samples = (duration_secs * sample_rate) as usize;
    let amplitude = 10.0f64.powf(input_gain_db / 20.0);
    let frequencies = [440.0, 880.0];

    // Audio Engine
    let mut config = EngineConfig::default();
    config.allow_virtual_output = true;
    config.output_device = Some(out_device.description().unwrap().name().to_string());
    config.output_sample_rate = sample_rate as u32;
    config.output_channels = 2;
    config.plugins = vec![PluginConfig::new(
        "gain",
        json!({ "gain_db": plugin_gain_db }),
    )];
    let engine = match AudioEngine::new(config) {
        Ok(e) => e,
        Err(e) => {
            common::loopback_unavailable(format_args!("Engine init failed: {e}"));
            return;
        }
    };

    // WAV file
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: sample_rate as u32,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let temp_file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    let mut writer = hound::WavWriter::create(temp_file.path(), spec).unwrap();
    for frame in 0..num_samples {
        for frequency in frequencies {
            let phase = std::f64::consts::TAU * frequency * frame as f64 / sample_rate;
            writer
                .write_sample((phase.sin() * amplitude * f64::from(i16::MAX)) as i16)
                .unwrap();
        }
    }
    writer.finalize().unwrap();

    // Capture (pre-allocate so the CoreAudio input callback never reallocates).
    let channels = in_config.channels() as usize;
    let initial_cap = ((duration_secs + 1.0) * sample_rate) as usize * channels;
    let captured_samples = Arc::new(Mutex::new(Vec::with_capacity(initial_cap)));
    let capture_clone = captured_samples.clone();
    let stream = in_device
        .build_input_stream(
            in_config.into(),
            move |data: &[f32], _: &_| {
                capture_clone.lock().unwrap().extend_from_slice(data);
            },
            move |err| eprintln!("Error: {err}"),
            None,
        )
        .expect("Stream failed");
    stream.play().expect("Play failed");

    // Playback
    if let Err(e) = engine.play(temp_file.path().to_path_buf()) {
        common::loopback_unavailable(format_args!("Playback failed: {e}"));
        return;
    }
    std::thread::sleep(Duration::from_secs_f64(duration_secs + 0.5));
    drop(stream);

    // Analysis
    let buffer = captured_samples.lock().unwrap();
    if buffer.is_empty() {
        common::loopback_unavailable(format_args!("No audio captured from loopback device."));
        return;
    }
    let frames = buffer.len() / channels;
    let start = sample_rate as usize / 2;
    let end = start + sample_rate as usize;
    if frames < end {
        common::loopback_unavailable(format_args!("Captured {frames} frames, need {end}"));
        return;
    }
    let window = &buffer[start * channels..end * channels];
    if window
        .chunks_exact(channels)
        .all(|frame| frame[..2].iter().all(|x| x.abs() < 0.001))
    {
        common::loopback_unavailable(format_args!("No stereo signal in the capture window"));
        return;
    }
    let expected_peak = 10.0_f64.powf((input_gain_db + plugin_gain_db) / 20.0);
    // Measure over 100 ms sub-windows and take the median so a single virtual-device
    // xrun (phase discontinuity) does not cancel out a coherent 1 s DFT, while any
    // persistent gain error or channel bleed fails across all sub-windows.
    let chunk_frames = (sample_rate as usize / 10).max(1);
    let chunk_samples = chunk_frames * channels;
    for channel in 0..2 {
        let measure_peak = |frequency: f64| {
            let mut peaks: Vec<f64> = window
                .chunks_exact(chunk_samples)
                .map(|chunk| {
                    let (mut re, mut im) = (0.0, 0.0);
                    for (i, frame) in chunk.chunks_exact(channels).enumerate() {
                        let phase = std::f64::consts::TAU * frequency * i as f64 / sample_rate;
                        let (sine, cosine) = phase.sin_cos();
                        re += f64::from(frame[channel]) * cosine;
                        im += f64::from(frame[channel]) * sine;
                    }
                    2.0 * re.hypot(im) / chunk_frames as f64
                })
                .collect();
            peaks.sort_by(f64::total_cmp);
            peaks[peaks.len() / 2]
        };
        let peak = measure_peak(frequencies[channel]);
        let bleed = measure_peak(frequencies[1 - channel]);
        println!(
            "Captured {frames} frames. Channel {channel}, {} Hz: peak {peak:.6}, other tone {bleed:.6}",
            frequencies[channel]
        );
        assert!(
            (peak - expected_peak).abs() < 0.05 * expected_peak,
            "Expected peak {expected_peak}, measured {peak} on channel {channel}"
        );
        assert!(
            bleed < 0.05 * expected_peak,
            "Opposite-channel tone measured {bleed} on channel {channel}"
        );
    }
}

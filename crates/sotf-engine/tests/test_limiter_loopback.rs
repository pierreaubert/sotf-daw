#![allow(clippy::field_reassign_with_default)]
use cpal::traits::{DeviceTrait, StreamTrait};
use serde_json::json;
use sotf_audio::engine::{AudioEngine, EngineConfig, PluginConfig};
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod common;

#[test]
fn test_limiter_loopback_verification() {
    let Some(((out_device, out_config), (in_device, in_config))) =
        common::loopback_pair(2..=u16::MAX)
    else {
        return;
    };
    let sample_rate = f64::from(out_config.sample_rate());

    // Parameters
    // Input: Sine Wave 0dBFS (Amplitude 1.0)
    // Limiter: Threshold -6.0dB (Amplitude 0.5)
    let threshold_db = -6.0;

    // Generate Signal
    let duration_secs = 2.0;
    let num_samples = (duration_secs * sample_rate) as usize;
    let amplitude = 1.0;
    let mut source_signal = Vec::with_capacity(num_samples);
    for i in 0..num_samples {
        let t = i as f64 / sample_rate;
        source_signal.push((t * 440.0 * 2.0 * std::f64::consts::PI).sin() * amplitude);
    }

    // Audio Engine
    let mut config = EngineConfig::default();
    config.allow_virtual_output = true;
    config.output_device = Some(out_device.description().unwrap().name().to_string());
    config.output_sample_rate = sample_rate as u32;
    config.output_channels = 2;
    config.plugins = vec![PluginConfig::new(
        "limiter",
        json!({
            "threshold_db": threshold_db,
            "release_ms": 100.0,
            "mix": 1.0
        }),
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
    for &sample in &source_signal {
        let amp = (sample * f64::from(i16::MAX)) as i16;
        writer.write_sample(amp).unwrap();
        writer.write_sample(amp).unwrap();
    }
    writer.finalize().unwrap();

    // Capture
    let captured_samples = Arc::new(Mutex::new(Vec::new()));
    let capture_clone = captured_samples.clone();
    let channels = in_config.channels() as usize;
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
    let captured_ch0: Vec<f32> = buffer.iter().step_by(channels).copied().collect();

    // Analyze steady state (skip first 0.5s)
    let start_idx = (0.5 * sample_rate) as usize;
    let end_idx = start_idx + (1.0 * sample_rate) as usize;
    if captured_ch0.len() < end_idx {
        common::loopback_unavailable(format_args!(
            "Recording too short ({} samples, need {}).",
            captured_ch0.len(),
            end_idx
        ));
        return;
    }

    let mut max_peak = 0.0f32;
    let mut sum_sq = 0.0;
    for &sample in &captured_ch0[start_idx..end_idx] {
        let val = sample.abs();
        if val > max_peak {
            max_peak = val;
        }
        sum_sq += val * val;
    }
    let rms = (sum_sq / (end_idx - start_idx) as f32).sqrt();
    let rms_db = 20.0 * rms.log10();
    let peak_db = 20.0 * max_peak.log10();

    println!("Measured Peak: {max_peak:.4} ({peak_db:.2} dBFS)");
    println!("Measured RMS:  {rms:.4} ({rms_db:.2} dBFS)");

    if max_peak < 0.001 {
        common::loopback_unavailable(format_args!(
            "No signal detected in loopback capture (virtual audio device may not be routing audio)."
        ));
        return;
    }

    // Assertions
    // Peak should be clamped to approx -6dB (0.5)
    // Allow slight overshoot (e.g. 0.5dB) due to limiter response time or inter-sample peaks?
    // Usually hard limiters are strict.
    // If output is 0.5, peak_db is -6.02.

    assert!(
        peak_db <= threshold_db + 0.5,
        "Peak exceeded threshold significantly: {peak_db:.2} dB (Threshold: {threshold_db:.2} dB)"
    );
    assert!(
        peak_db >= threshold_db - 1.0,
        "Signal attenuated too much: {peak_db:.2} dB"
    );

    // Check if it's actually limited (source was 0dBFS)
    // If limiter was bypassed, peak would be ~0dBFS.
    assert!(
        peak_db < -1.0,
        "Limiter inactive? Peak is {peak_db:.2} dBFS"
    );

    println!("Test PASSED: Limiter clamped signal to threshold.");
}

//! Explicit export tails have a duration contract even for recursive effects.

use super::*;
use crate::offline_renderer::render_offline_with_tail;
use std::time::Duration;

fn read_float(path: &Path) -> (hound::WavSpec, Vec<f32>) {
    let reader = hound::WavReader::open(path).unwrap();
    let spec = reader.spec();
    let samples = reader.into_samples::<f32>().map(Result::unwrap).collect();
    (spec, samples)
}

#[test]
fn recursive_effects_preserve_final_impulse_through_wav_export_and_native_drain() {
    let dir = tempfile::tempdir().unwrap();
    let program_frames = 73;
    for (kind, params, impulse, outputs) in [
        (
            "stereo_imager",
            serde_json::json!({"low_width": 0.5}),
            vec![0.5, -0.5],
            2,
        ),
        (
            "ambisonics_decoder",
            serde_json::json!({
                "order": 1, "target_layout": "5.1", "dual_band": true, "algorithm": "mode_matching"
            }),
            vec![0.5, -0.25, 0.0, 0.125],
            6,
        ),
        (
            "ambisonics_decoder",
            serde_json::json!({
                "order": 1, "target_layout": "7.1.4", "dual_band": true, "algorithm": "allrad"
            }),
            vec![0.25, 0.5, -0.25, -0.5],
            12,
        ),
    ] {
        let inputs = impulse.len();
        let plugins = vec![PluginConfig {
            plugin_type: kind.into(),
            parameters: params,
        }];
        for rate in [44_100, 48_000, 96_000] {
            let extra_frames = rate as usize / 10;
            let mut program = vec![0.0_f32; program_frames * inputs];
            program[(program_frames - 1) * inputs..].copy_from_slice(&impulse);
            let write_source = |name: &str, padding: usize| {
                let path = dir.path().join(name);
                let mut wav = hound::WavWriter::create(
                    &path,
                    hound::WavSpec {
                        channels: inputs as u16,
                        sample_rate: rate,
                        bits_per_sample: 32,
                        sample_format: hound::SampleFormat::Float,
                    },
                )
                .unwrap();
                for &sample in &program {
                    wav.write_sample(sample).unwrap();
                }
                for _ in 0..padding * inputs {
                    wav.write_sample(0.0_f32).unwrap();
                }
                wav.finalize().unwrap();
                path
            };
            let source = write_source("source.wav", 0);
            let padded = write_source("padded.wav", extra_frames);
            let mut config = OfflineRenderConfig::new(
                AudioSource::File(padded),
                dir.path().join("reference.wav"),
            );
            config.plugins = plugins.clone();
            config.frame_size = 64;
            render_offline(&config, None).unwrap();
            let (spec, reference) = read_float(&config.output_path);
            assert_eq!(usize::from(spec.channels), outputs, "{kind}");
            let suffix = &reference[program_frames * outputs..];
            assert!(
                suffix.iter().any(|s| s.abs() > 1e-5),
                "{kind} needs an observable response"
            );

            config.source = AudioSource::File(source);
            config.output_path = dir.path().join("export.wav");
            for block in [17, 128] {
                config.frame_size = block;
                render_offline_with_tail(&config, Duration::from_millis(100), None).unwrap();
                let (_, actual) = read_float(&config.output_path);
                assert_eq!(actual.len(), (program_frames + extra_frames) * outputs);
                assert_eq!(
                    actual, reference,
                    "{kind} at {rate} with {block}-frame blocks"
                );
            }

            let (mut host, warnings) =
                crate::engine::build_plugin_host(&plugins, rate, inputs).unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
            let mut output = vec![0.0; program_frames * outputs];
            assert_eq!(host.process(&program, &mut output).unwrap(), program_frames);
            let mut chunk = vec![0.0; host.drain_output_frames_max() * outputs];
            let mut drained_samples = 0;
            loop {
                let result = host.drain(&mut chunk).unwrap();
                let end = drained_samples + result.frames * outputs;
                assert_eq!(
                    chunk[..result.frames * outputs],
                    suffix[drained_samples..end],
                    "{kind} native drain at {rate}"
                );
                drained_samples = end;
                if result.complete {
                    break;
                }
                assert!(result.frames > 0);
            }
            assert!(drained_samples > 0);
            assert!(suffix[drained_samples..].iter().all(|s| s.abs() < 1e-10));
        }
    }
}

#[test]
fn channel_changing_host_respects_explicit_compressor_cutoff() {
    use sotf_plugins::plugin_multiband_compressor::MultibandCompressorPlugin;
    use sotf_plugins::{DawHost, ParametricInPlacePluginAdapter, create_plugin};

    let make_host = |cutoff| {
        let mut host = DawHost::new(4, 48_000);
        let decoder = create_plugin(
            "ambisonics_decoder",
            &serde_json::json!({
                "order": 1, "target_layout": "5.1", "dual_band": false
            }),
            4,
            48_000,
        )
        .unwrap();
        host.add_plugin(decoder).unwrap();
        let mut compressor = MultibandCompressorPlugin::new(6);
        compressor.set_recursive_tail_render_frames(cutoff).unwrap();
        host.add_plugin(Box::new(ParametricInPlacePluginAdapter::new(compressor)))
            .unwrap();
        host.build().unwrap();
        host
    };
    let mut candidate = make_host(Some(513));
    let mut reference = make_host(None);
    let impulse = [0.5, -0.2, -0.25, 0.0];
    for host in [&mut candidate, &mut reference] {
        host.process(&impulse, &mut [0.0; 6]).unwrap();
    }
    let mut expected = vec![0.0; 513 * 6];
    assert_eq!(
        reference
            .process(&vec![0.0; 513 * 4], &mut expected)
            .unwrap(),
        513
    );
    assert!(expected.iter().any(|s| s.abs() > 1e-6));
    let mut chunk = vec![0.0; candidate.drain_output_frames_max() * 6];
    let mut actual = Vec::new();
    for _ in 0..5 {
        let step = candidate.drain(&mut chunk).unwrap();
        actual.extend_from_slice(&chunk[..step.frames * 6]);
        if step.complete {
            break;
        }
    }
    assert_eq!(actual, expected);
    let mut chunk = vec![0.0; reference.drain_output_frames_max() * 6];
    assert!(
        reference
            .drain(&mut chunk)
            .unwrap_err()
            .contains("infinite tail")
    );
}

#[test]
fn parallel_export_preserves_compressor_release_across_slice_boundaries() {
    use crate::offline_renderer::render_offline_parallel;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("levels.wav");
    let rate = 48_000;
    let mut wav = hound::WavWriter::create(
        &path,
        hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        },
    )
    .unwrap();
    for i in 0..4 * rate {
        let amplitude = if i < rate / 2 { 0.9 } else { 0.02 };
        let phase = std::f32::consts::TAU * 500.0 * i as f32 / rate as f32;
        wav.write_sample(amplitude * phase.sin()).unwrap();
    }
    wav.finalize().unwrap();
    let mut config =
        OfflineRenderConfig::new(AudioSource::File(path), dir.path().join("serial.wav"));
    config.plugins.push(PluginConfig {
        plugin_type: "compressor".into(),
        parameters: serde_json::json!({"threshold_db":-24.0, "ratio":8.0,
            "release_ms":1000.0, "hold_ms":1000.0, "attack_ms":1.0, "auto_makeup":false}),
    });
    render_offline(&config, None).unwrap();
    let (_, reference) = read_float(&config.output_path);
    let window = 2 * rate as usize..2 * rate as usize + 480;
    let peak = reference[window.clone()]
        .iter()
        .fold(0.0_f32, |p, x| p.max(x.abs()));
    assert!(
        peak > 0.001 && peak < 0.019,
        "Detector history must affect the slice boundary, peak {peak}"
    );
    config.output_path = dir.path().join("parallel.wav");
    render_offline_parallel(&config, 2, None).unwrap();
    let (_, actual) = read_float(&config.output_path);
    assert_eq!(actual.len(), reference.len());
    assert!(
        actual
            .iter()
            .zip(reference)
            .all(|(a, b)| (a - b).abs() < 1e-6)
    );
}

#[test]
fn unapplied_effect_prevents_overwriting_wav_in_both_export_modes() {
    use crate::offline_renderer::render_offline_parallel;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("input.wav");
    create_impulse_test_wav(&source, 1024, &[0]);
    let destination = dir.path().join("previous.wav");
    std::fs::write(&destination, b"previous export").unwrap();
    let mut config = OfflineRenderConfig::new(AudioSource::File(source), &destination);
    config.plugins.push(PluginConfig {
        plugin_type: "stereo_imager".into(),
        parameters: serde_json::json!({}),
    });
    for threads in [1, 4] {
        let error = render_offline_parallel(&config, threads, None).unwrap_err();
        assert!(error.contains("stereo_imager"), "{error}");
        assert_eq!(std::fs::read(&destination).unwrap(), b"previous export");
    }
}

#[test]
fn explicit_tail_renders_analytic_feedback_echoes_and_preserves_zero_default() {
    let dir = std::env::temp_dir().join("sotf_offline_explicit_tail_echoes");
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.wav");
    create_impulse_test_wav(&input, 73, &[72]);
    let mut config = OfflineRenderConfig::new(AudioSource::File(input), dir.join("output.wav"));
    config.plugins.push(PluginConfig {
        plugin_type: "delay".into(),
        parameters: serde_json::json!({"delay_ms":3.0,"mix":1.0,"feedback":0.5}),
    });
    for block in [1, 127, 1024] {
        config.frame_size = block;
        render_offline(&config, None).unwrap();
        let (_, original) = read_float(&config.output_path);
        assert_eq!(original.len(), 73);
        assert!(original.iter().all(|&x| x == 0.0));
        render_offline_with_tail(&config, Duration::ZERO, None).unwrap();
        assert_eq!(read_float(&config.output_path).1, original);
        let mut progress = Vec::new();
        render_offline_with_tail(
            &config,
            Duration::from_millis(30),
            Some(&mut |value: &RenderProgress| {
                progress.push((value.frames_processed, value.total_frames));
            }),
        )
        .unwrap();
        let (spec, samples) = read_float(&config.output_path);
        assert_eq!(spec.sample_rate, 48000);
        assert_eq!(samples.len(), 73 + 1440);
        assert_eq!(progress.last(), Some(&(1513, Some(1513))));
        assert!(progress.windows(2).all(|p| p[0].0 <= p[1].0));
        for (frame, &value) in samples.iter().enumerate() {
            let expected = if frame > 72 && (frame - 72).is_multiple_of(144) {
                0.5f32.powi(((frame - 72) / 144 - 1) as i32)
            } else {
                0.0
            };
            assert!(
                (value - expected).abs() < 2e-6,
                "block{block}, frame{frame}: {value} vs {expected}"
            );
        }
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn explicit_tail_uses_export_clock_through_source_and_chain_resampling() {
    let dir = std::env::temp_dir().join("sotf_offline_tail_export_clock");
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.wav");
    create_test_wav(&input, 44100, 2, 997);
    let mut config = OfflineRenderConfig::new(AudioSource::File(input), dir.join("output.wav"));
    config.output_sample_rate = Some(48000);
    config.plugins.push(PluginConfig {
        plugin_type: "resampler".into(),
        parameters: serde_json::json!({"input_sample_rate":48000,"output_sample_rate":96000,"chunk_size":64}),
    });
    let (host, _) = crate::engine::build_plugin_host(&config.plugins, 48000, 2).unwrap();
    assert_eq!(host.output_sample_rate(48000.0).unwrap(), 96000.0);
    for block in [127, 1024] {
        config.frame_size = block;
        let mut final_progress = None;
        render_offline_with_tail(
            &config,
            Duration::from_nanos(10_000_001),
            Some(&mut |p: &RenderProgress| {
                final_progress = Some((p.frames_processed, p.total_frames));
            }),
        )
        .unwrap();
        let (spec, samples) = read_float(&config.output_path);
        let expected = (997usize * 48000).div_ceil(44100) + 481;
        assert_eq!(spec.sample_rate, 48000);
        assert_eq!(spec.channels, 2);
        assert_eq!(samples.len(), expected * 2);
        assert_eq!(
            final_progress,
            Some((expected as u64, Some(expected as u64)))
        );
        assert!(samples.iter().all(|x| x.is_finite()));
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn unrepresentable_tail_does_not_truncate_existing_output() {
    let dir = std::env::temp_dir().join("sotf_offline_tail_preflight");
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("input.wav");
    create_constant_test_wav(&input, 48000, 1, 1, 0.25);
    let output = dir.join("output.wav");
    std::fs::write(&output, b"existing output must survive preflight").unwrap();
    let config = OfflineRenderConfig::new(AudioSource::File(input), &output);
    let error = render_offline_with_tail(&config, Duration::MAX, None).unwrap_err();
    assert!(error.contains("tail duration"), "{error}");
    assert_eq!(
        std::fs::read(output).unwrap(),
        b"existing output must survive preflight"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn tail_preserves_source_converter_response_like_explicit_source_padding() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original.wav");
    let padded = dir.path().join("padded.wav");
    for (path, frames) in [(&original, 441), (&padded, 882)] {
        let mut writer = hound::WavWriter::create(
            path,
            hound::WavSpec {
                channels: 1,
                sample_rate: 44100,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            },
        )
        .unwrap();
        for frame in 0..frames {
            writer
                .write_sample(if frame == 440 { 1.0f32 } else { 0.0 })
                .unwrap();
        }
        writer.finalize().unwrap();
    }
    for block in [127, 1024] {
        let mut candidate = OfflineRenderConfig::new(
            AudioSource::File(original.clone()),
            dir.path().join("candidate.wav"),
        );
        candidate.output_sample_rate = Some(48000);
        candidate.frame_size = block;
        let mut reference = candidate.clone();
        reference.source = AudioSource::File(padded.clone());
        reference.output_path = dir.path().join("reference.wav");
        render_offline_with_tail(&candidate, Duration::from_millis(10), None).unwrap();
        render_offline(&reference, None).unwrap();
        let actual = read_float(&candidate.output_path).1;
        let expected = read_float(&reference.output_path).1;
        assert_eq!(actual.len(), 960);
        assert_eq!(actual.len(), expected.len());
        for (index, (&actual, &expected)) in actual.iter().zip(&expected).enumerate() {
            assert!(
                (actual - expected).abs() < 2e-6,
                "block{block}, sample{index}: {actual} vs {expected}"
            );
        }
    }
}

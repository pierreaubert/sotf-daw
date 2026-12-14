// Property-based tests for sotf-plugin-spectral-compressor

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_spectral_compressor::{SpectralCompressorPlugin, SpectralCompressorPluginParams};

fn sine_block(amplitude: f32, freq_hz: f32, frames: usize, channels: usize) -> Vec<f32> {
    let mut buf = vec![0.0_f32; frames * channels];
    for frame in 0..frames {
        let s = amplitude * (frame as f32 * freq_hz * std::f32::consts::TAU / 48_000.0).sin();
        for ch in 0..channels {
            buf[frame * channels + ch] = s;
        }
    }
    buf
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn process_finite_output(
        fft_size_index in 0usize..2usize,
        threshold_db in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        attack_ms in 0.1f32..100.0f32,
        release_ms in 10.0f32..1000.0f32,
        knee_db in 0.0f32..20.0f32,
        spectral_smoothing in 0.0f32..1.0f32,
        mix in 0.0f32..1.0f32,
        target_mode in 0usize..3usize,
        delta_listen in prop::bool::ANY,
        adaptive_threshold in prop::bool::ANY,
        adaptive_offset_db in -20.0f32..20.0f32,
        channel_link in 0.0f32..1.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = SpectralCompressorPluginParams {
            fft_size_index,
            threshold_db,
            ratio,
            attack_ms,
            release_ms,
            knee_db,
            spectral_smoothing,
            mix,
            target_mode,
            delta_listen,
            adaptive_threshold,
            adaptive_offset_db,
            channel_link,
        };
        let mut p = SpectralCompressorPlugin::try_from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 2048;
        let mut buf = sine_block(amplitude, 1000.0, frames, 2);
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "process_in_place produced non-finite output"
        );
    }

    #[test]
    fn parameter_roundtrip(
        threshold in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        attack in 0.1f32..100.0f32,
        release in 10.0f32..1000.0f32,
        knee in 0.0f32..20.0f32,
        spectral_smoothing in 0.0f32..1.0f32,
        mix in 0.0f32..1.0f32,
        target_mode in 0i32..3i32,
        delta_listen in prop::bool::ANY,
        adaptive_threshold in prop::bool::ANY,
        adaptive_offset_db in -20.0f32..20.0f32,
        channel_link in 0.0f32..1.0f32,
    ) {
        let params = SpectralCompressorPluginParams {
            fft_size_index: 0,
            ..Default::default()
        };
        let mut p = SpectralCompressorPlugin::try_from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        for (key, value) in [
            ("threshold", threshold),
            ("ratio", ratio),
            ("attack", attack),
            ("release", release),
            ("knee", knee),
            ("spectral_smoothing", spectral_smoothing),
            ("mix", mix),
            ("adaptive_offset_db", adaptive_offset_db),
            ("channel_link", channel_link),
        ] {
            p.set_parameter(ParameterId::from(key), ParameterValue::Float(value))
                .unwrap();
            let got = p
                .get_parameter(&ParameterId::from(key))
                .unwrap()
                .as_float()
                .unwrap();
            prop_assert!((got - value).abs() < 1e-4, "{key} roundtrip drift: {value} -> {got}");
        }

        p.set_parameter(
            ParameterId::from("target_mode"),
            ParameterValue::Int(target_mode),
        )
        .unwrap();
        prop_assert_eq!(
            p.get_parameter(&ParameterId::from("target_mode"))
                .unwrap()
                .as_int(),
            Some(target_mode)
        );

        for (key, value) in [
            ("delta_listen", delta_listen),
            ("adaptive_threshold", adaptive_threshold),
        ] {
            p.set_parameter(ParameterId::from(key), ParameterValue::Bool(value))
                .unwrap();
            prop_assert_eq!(
                p.get_parameter(&ParameterId::from(key)).unwrap().as_bool(),
                Some(value)
            );
        }
    }

    #[test]
    fn silence_in_silence_out(
        threshold_db in -60.0f32..0.0f32,
        target_mode in 0usize..3usize,
        adaptive_threshold in prop::bool::ANY,
        delta_listen in prop::bool::ANY,
    ) {
        let params = SpectralCompressorPluginParams {
            fft_size_index: 0,
            threshold_db,
            target_mode,
            adaptive_threshold,
            delta_listen,
            ..Default::default()
        };
        let mut p = SpectralCompressorPlugin::try_from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 2048;
        let mut buf = vec![0.0_f32; frames * 2];
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        let max_abs = buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        prop_assert!(
            buf.iter().all(|s| s.is_finite()) && max_abs < 1e-6,
            "silence produced non-zero output: max_abs={}",
            max_abs
        );
    }

    #[test]
    fn dry_mix_passthrough_after_latency(
        threshold_db in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = SpectralCompressorPluginParams {
            fft_size_index: 0,
            threshold_db,
            ratio,
            mix: 0.0,
            delta_listen: false,
            ..Default::default()
        };
        let mut p = SpectralCompressorPlugin::try_from_params(1, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let latency = p.latency_samples();
        let frames = latency + 512;
        let input = sine_block(amplitude, 440.0, frames, 1);
        let mut output = input.clone();
        p.process_in_place(&mut output, &ProcessContext::new(48_000, frames))
            .unwrap();

        let max_err = output[latency..]
            .iter()
            .zip(&input[..frames - latency])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        prop_assert!(
            max_err < 1e-4,
            "mix=0 should pass delayed dry signal through unchanged: max_err={}",
            max_err
        );
    }

    #[test]
    fn reset_determinism(
        threshold_db in -40.0f32..-6.0f32,
        target_mode in 0usize..3usize,
        adaptive_threshold in prop::bool::ANY,
        amplitude in 0.1f32..0.9f32,
    ) {
        let params = SpectralCompressorPluginParams {
            fft_size_index: 0,
            threshold_db,
            target_mode,
            adaptive_threshold,
            ..Default::default()
        };
        let mut p = SpectralCompressorPlugin::try_from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 2048;
        let input = sine_block(amplitude, 1000.0, frames, 2);
        let ctx = ProcessContext::new(48_000, frames);

        let mut first = input.clone();
        p.process_in_place(&mut first, &ctx).unwrap();

        p.reset();
        let mut second = input;
        p.process_in_place(&mut second, &ctx).unwrap();

        prop_assert_eq!(first, second, "reset() should yield identical output");
    }

    #[test]
    fn nan_parameters_rejected(target_mode in 0usize..3usize) {
        let params = SpectralCompressorPluginParams {
            fft_size_index: 0,
            target_mode,
            ..Default::default()
        };
        let mut p = SpectralCompressorPlugin::try_from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        for key in [
            "threshold",
            "ratio",
            "attack",
            "release",
            "knee",
            "spectral_smoothing",
            "mix",
            "adaptive_offset_db",
            "channel_link",
        ] {
            prop_assert!(
                p.set_parameter(ParameterId::from(key), ParameterValue::Float(f32::NAN))
                    .is_err(),
                "{key} accepted NaN"
            );
        }
    }
}

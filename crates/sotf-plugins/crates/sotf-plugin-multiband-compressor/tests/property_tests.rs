// Property-based tests for sotf-plugin-multiband-compressor

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_multiband_compressor::params::DETECTION_MODES;
use sotf_plugin_multiband_compressor::{
    MultibandCompressorPlugin, MultibandCompressorPluginParams,
};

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
        num_bands in 1usize..=5usize,
        threshold_db in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        attack_ms in 0.1f32..100.0f32,
        release_ms in 10.0f32..1000.0f32,
        knee_db in 0.0f32..20.0f32,
        range_db in 0.0f32..120.0f32,
        hold_ms in 0.0f32..500.0f32,
        mix in 0.0f32..1.0f32,
        ms_mode in prop::bool::ANY,
        link_channels in prop::bool::ANY,
        link_amount in 0.0f32..1.0f32,
        sidechain_tilt_db in -6.0f32..6.0f32,
        per_band_lookahead_ms in 0.0f32..10.0f32,
        det_idx in 0..DETECTION_MODES.len(),
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = MultibandCompressorPluginParams {
            num_bands,
            threshold_db,
            ratio,
            attack_ms,
            release_ms,
            knee_db,
            range_db,
            hold_ms,
            mix,
            ms_mode,
            link_channels,
            link_amount,
            sidechain_tilt_db,
            per_band_lookahead_ms,
            detection_mode: Some(DETECTION_MODES[det_idx].to_string()),
            ..Default::default()
        };
        let mut p = MultibandCompressorPlugin::try_from_params(2, params, 48_000.0).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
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
        mix in 0.0f32..1.0f32,
        sidechain_tilt_db in -6.0f32..6.0f32,
        link_amount in 0.0f32..1.0f32,
        range_db in 0.0f32..120.0f32,
        hold_ms in 0.0f32..1000.0f32,
        ms_mode in prop::bool::ANY,
    ) {
        let mut p = MultibandCompressorPlugin::new(2);
        p.initialize(48_000.0).unwrap();

        for (key, value) in [
            ("threshold", threshold),
            ("ratio", ratio),
            ("attack", attack),
            ("release", release),
            ("knee", knee),
            ("mix", mix),
            ("sidechain_tilt_db", sidechain_tilt_db),
            ("link_amount", link_amount),
            ("range_db", range_db),
            ("hold_ms", hold_ms),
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

        p.set_parameter(ParameterId::from("ms_mode"), ParameterValue::Bool(ms_mode))
            .unwrap();
        prop_assert_eq!(
            p.get_parameter(&ParameterId::from("ms_mode"))
                .unwrap()
                .as_bool(),
            Some(ms_mode)
        );
    }

    #[test]
    fn silence_in_silence_out(
        num_bands in 1usize..=4usize,
        threshold_db in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
    ) {
        let params = MultibandCompressorPluginParams {
            num_bands,
            threshold_db,
            ratio,
            ..Default::default()
        };
        let mut p = MultibandCompressorPlugin::try_from_params(2, params, 48_000.0).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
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
    fn dry_mix_passthrough(
        num_bands in 1usize..=4usize,
        threshold_db in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = MultibandCompressorPluginParams {
            num_bands,
            threshold_db,
            ratio,
            mix: 0.0,
            per_band_lookahead_ms: 0.0,
            ..Default::default()
        };
        let mut p = MultibandCompressorPlugin::try_from_params(2, params, 48_000.0).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let input = sine_block(amplitude, 1000.0, frames, 2);
        let mut output = input.clone();
        p.process_in_place(&mut output, &ProcessContext::new(48_000, frames))
            .unwrap();

        let max_err = input
            .iter()
            .zip(&output)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        prop_assert!(
            max_err < 1e-4,
            "mix=0 should pass signal through unchanged: max_err={}",
            max_err
        );
    }

    #[test]
    fn reset_determinism(
        num_bands in 1usize..=4usize,
        threshold_db in -40.0f32..-6.0f32,
        ratio in 2.0f32..10.0f32,
        amplitude in 0.1f32..0.9f32,
    ) {
        let params = MultibandCompressorPluginParams {
            num_bands,
            threshold_db,
            ratio,
            ..Default::default()
        };
        let mut p = MultibandCompressorPlugin::try_from_params(2, params, 48_000.0).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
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
    fn nan_parameters_rejected(num_bands in 1usize..=4usize) {
        let params = MultibandCompressorPluginParams {
            num_bands,
            ..Default::default()
        };
        let mut p = MultibandCompressorPlugin::try_from_params(2, params, 48_000.0).unwrap();
        p.initialize(48_000.0).unwrap();

        for key in [
            "threshold",
            "ratio",
            "attack",
            "release",
            "knee",
            "mix",
            "sidechain_tilt_db",
            "link_amount",
            "range_db",
            "hold_ms",
        ] {
            prop_assert!(
                p.set_parameter(ParameterId::from(key), ParameterValue::Float(f32::NAN))
                    .is_err(),
                "{key} accepted NaN"
            );
        }
    }
}

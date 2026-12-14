// Property-based tests for sotf-plugin-multiband-expander

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_multiband_expander::params::DETECTION_MODES;
use sotf_plugin_multiband_expander::{MultibandExpanderPlugin, MultibandExpanderPluginParams};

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
    fn process_finite_output_time_domain(
        num_bands in 1usize..=5usize,
        threshold_db in -80.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        attack_ms in 0.1f32..50.0f32,
        release_ms in 10.0f32..2000.0f32,
        range_db in 0.0f32..80.0f32,
        knee_db in 0.0f32..20.0f32,
        hysteresis_db in 0.0f32..12.0f32,
        hold_ms in 0.0f32..500.0f32,
        mix in 0.0f32..1.0f32,
        link_channels in prop::bool::ANY,
        det_idx in 0..DETECTION_MODES.len(),
        lookahead_ms in 0.0f32..10.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = MultibandExpanderPluginParams {
            num_bands,
            threshold_db,
            ratio,
            attack_ms,
            release_ms,
            range_db,
            knee_db,
            hysteresis_db,
            hold_ms,
            mix,
            link_channels,
            detection_mode: DETECTION_MODES[det_idx].to_string(),
            lookahead_ms,
            processing_mode: "time_domain".to_string(),
            ..Default::default()
        };
        let mut p = MultibandExpanderPlugin::with_params(2, params);
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let mut buf = sine_block(amplitude, 1000.0, frames, 2);
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "time_domain process_in_place produced non-finite output"
        );
    }

    #[test]
    fn process_finite_output_spectral(
        num_bands in 2usize..=4usize,
        threshold_db in -80.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        range_db in 0.0f32..80.0f32,
        knee_db in 0.0f32..20.0f32,
        mix in 0.0f32..1.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = MultibandExpanderPluginParams {
            num_bands,
            threshold_db,
            ratio,
            range_db,
            knee_db,
            mix,
            processing_mode: "spectral".to_string(),
            ..Default::default()
        };
        let mut p = MultibandExpanderPlugin::with_params(2, params);
        p.initialize(48_000.0).unwrap();

        let frames = 1024;
        let mut buf = sine_block(amplitude, 1000.0, frames, 2);
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "spectral process_in_place produced non-finite output"
        );
    }

    #[test]
    fn parameter_roundtrip(
        threshold in -80.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        attack in 0.1f32..50.0f32,
        release in 10.0f32..2000.0f32,
        range in 0.0f32..80.0f32,
        knee in 0.0f32..20.0f32,
        hysteresis in 0.0f32..12.0f32,
        hold in 0.0f32..500.0f32,
        mix in 0.0f32..1.0f32,
        link_channels in prop::bool::ANY,
    ) {
        let mut p = MultibandExpanderPlugin::new(2);
        p.initialize(48_000.0).unwrap();

        for (key, value) in [
            ("threshold", threshold),
            ("ratio", ratio),
            ("attack", attack),
            ("release", release),
            ("range", range),
            ("knee", knee),
            ("hysteresis", hysteresis),
            ("hold", hold),
            ("mix", mix),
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
            ParameterId::from("link_channels"),
            ParameterValue::Bool(link_channels),
        )
        .unwrap();
        prop_assert_eq!(
            p.get_parameter(&ParameterId::from("link_channels"))
                .unwrap()
                .as_bool(),
            Some(link_channels)
        );
    }

    #[test]
    fn silence_in_silence_out(
        num_bands in 1usize..=4usize,
        threshold_db in -80.0f32..0.0f32,
        range_db in 0.0f32..80.0f32,
        spectral in prop::bool::ANY,
    ) {
        let params = MultibandExpanderPluginParams {
            num_bands: if spectral { num_bands.max(2) } else { num_bands },
            threshold_db,
            range_db,
            processing_mode: if spectral {
                "spectral".to_string()
            } else {
                "time_domain".to_string()
            },
            ..Default::default()
        };
        let mut p = MultibandExpanderPlugin::with_params(2, params);
        p.initialize(48_000.0).unwrap();

        let frames = if spectral { 1024 } else { 256 };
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
        threshold_db in -80.0f32..0.0f32,
        range_db in 0.0f32..80.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = MultibandExpanderPluginParams {
            num_bands,
            threshold_db,
            range_db,
            mix: 0.0,
            lookahead_ms: 0.0,
            processing_mode: "time_domain".to_string(),
            ..Default::default()
        };
        let mut p = MultibandExpanderPlugin::with_params(2, params);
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
        num_bands in 2usize..=4usize,
        threshold_db in -60.0f32..-10.0f32,
        spectral in prop::bool::ANY,
        amplitude in 0.05f32..0.9f32,
    ) {
        let params = MultibandExpanderPluginParams {
            num_bands,
            threshold_db,
            processing_mode: if spectral {
                "spectral".to_string()
            } else {
                "time_domain".to_string()
            },
            ..Default::default()
        };
        let mut p = MultibandExpanderPlugin::with_params(2, params);
        p.initialize(48_000.0).unwrap();

        let frames = if spectral { 1024 } else { 256 };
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
        let params = MultibandExpanderPluginParams {
            num_bands,
            ..Default::default()
        };
        let mut p = MultibandExpanderPlugin::with_params(2, params);
        p.initialize(48_000.0).unwrap();

        for key in [
            "threshold",
            "ratio",
            "attack",
            "release",
            "range",
            "knee",
            "hysteresis",
            "hold",
            "mix",
        ] {
            prop_assert!(
                p.set_parameter(ParameterId::from(key), ParameterValue::Float(f32::NAN))
                    .is_err(),
                "{key} accepted NaN"
            );
        }
    }
}

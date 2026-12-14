// Property-based tests for sotf-plugin-dynamic-eq

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_dynamic_eq::{
    DynEqBandParams, DynEqPlacement, DynEqShape, DynamicEqPlugin, DynamicEqPluginParams,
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

fn shape_strategy() -> impl Strategy<Value = DynEqShape> {
    (0..4i32).prop_map(|i| DynEqShape::from_choice_index(i).unwrap())
}

fn placement_strategy() -> impl Strategy<Value = DynEqPlacement> {
    (0..5i32).prop_map(|i| DynEqPlacement::from_choice_index(i).unwrap())
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn process_finite_output(
        num_bands in 1usize..=4usize,
        threshold in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        attack_ms in 0.1f32..100.0f32,
        release_ms in 10.0f32..1000.0f32,
        knee in 0.0f32..20.0f32,
        link_channels in prop::bool::ANY,
        mix in 0.0f32..1.0f32,
        band_freq in 30.0f32..18000.0f32,
        band_q in 0.2f32..8.0f32,
        band_gain in -24.0f32..24.0f32,
        band_shape in shape_strategy(),
        band_placement in placement_strategy(),
        shelf_slope in 0.1f32..1.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let bands: Vec<DynEqBandParams> = (0..num_bands)
            .map(|i| DynEqBandParams {
                shape: band_shape,
                placement: band_placement,
                shelf_slope,
                frequency: (band_freq * (1.0 + i as f32 * 0.25)).clamp(20.0, 18000.0),
                q: band_q,
                gain: band_gain,
                band_threshold: threshold,
                band_ratio: ratio,
                active: true,
                solo: false,
            })
            .collect();

        let params = DynamicEqPluginParams {
            num_bands,
            threshold,
            ratio,
            attack_ms,
            release_ms,
            knee,
            link_channels,
            mix,
            bands,
            stereo_pairs: None,
        };
        let mut p = DynamicEqPlugin::try_from_params(2, params).unwrap();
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
        band_threshold in -60.0f32..0.0f32,
        band_ratio in 1.0f32..20.0f32,
    ) {
        let mut p = DynamicEqPlugin::new(2);
        p.initialize(48_000.0).unwrap();

        for (key, value) in [
            ("threshold", threshold),
            ("ratio", ratio),
            ("attack", attack),
            ("release", release),
            ("knee", knee),
            ("mix", mix),
            ("band_0_band_threshold", band_threshold),
            ("band_0_band_ratio", band_ratio),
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
    }

    #[test]
    fn silence_in_silence_out(
        band_gain in -24.0f32..24.0f32,
        band_shape in shape_strategy(),
        band_placement in placement_strategy(),
    ) {
        let params = DynamicEqPluginParams {
            num_bands: 2,
            bands: vec![
                DynEqBandParams {
                    shape: band_shape,
                    placement: band_placement,
                    gain: band_gain,
                    ..Default::default()
                },
                DynEqBandParams::default(),
            ],
            ..Default::default()
        };
        let mut p = DynamicEqPlugin::try_from_params(2, params).unwrap();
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
        band_gain in -24.0f32..24.0f32,
        band_shape in shape_strategy(),
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = DynamicEqPluginParams {
            num_bands: 1,
            mix: 0.0,
            bands: vec![DynEqBandParams {
                shape: band_shape,
                gain: band_gain,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut p = DynamicEqPlugin::try_from_params(2, params).unwrap();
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
    fn zero_gain_bands_passthrough(
        band_freq in 100.0f32..10000.0f32,
        band_q in 0.5f32..5.0f32,
        band_shape in shape_strategy(),
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = DynamicEqPluginParams {
            num_bands: 1,
            mix: 1.0,
            bands: vec![DynEqBandParams {
                shape: band_shape,
                frequency: band_freq,
                q: band_q,
                gain: 0.0,
                active: true,
                solo: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut p = DynamicEqPlugin::try_from_params(2, params).unwrap();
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
            "0 dB target gain should pass signal through unchanged: max_err={}",
            max_err
        );
    }

    #[test]
    fn reset_determinism(
        band_gain in -18.0f32..18.0f32,
        band_shape in shape_strategy(),
        amplitude in 0.1f32..0.9f32,
    ) {
        let params = DynamicEqPluginParams {
            num_bands: 2,
            threshold: -30.0,
            ratio: 4.0,
            bands: vec![
                DynEqBandParams {
                    shape: band_shape,
                    frequency: 1000.0,
                    gain: band_gain,
                    ..Default::default()
                },
                DynEqBandParams {
                    shape: band_shape,
                    frequency: 4000.0,
                    gain: -band_gain * 0.5,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut p = DynamicEqPlugin::try_from_params(2, params).unwrap();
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
        let params = DynamicEqPluginParams {
            num_bands,
            bands: vec![DynEqBandParams::default(); num_bands],
            ..Default::default()
        };
        let mut p = DynamicEqPlugin::try_from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        for key in [
            "threshold",
            "ratio",
            "attack",
            "release",
            "knee",
            "mix",
            "band_0_band_threshold",
            "band_0_band_ratio",
        ] {
            prop_assert!(
                p.set_parameter(ParameterId::from(key), ParameterValue::Float(f32::NAN))
                    .is_err(),
                "{key} accepted NaN"
            );
        }
    }
}

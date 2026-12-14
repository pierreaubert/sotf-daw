// Property-based tests for sotf-plugin-ambisonics.
//
// Invariants exercised:
//   - Finite speaker output across randomized valid (order, target_layout, algorithm, max_re, dual_band) configs.
//   - reset() determinism: processing the same HOA block after reset() yields identical output (including dual-band LR4 state).
//   - Silence-in produces exact zero output on all output channels.
//   - Linearity: scaling the input HOA signal by a scalar k scales the decoded output by k.
//   - Structural parameter readback matches constructed config.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_ambisonics::{AmbisonicsDecoderConfig, AmbisonicsDecoderPlugin};

const SR: f64 = 48_000.0;
const FRAMES: usize = 64;

fn valid_order_and_layout_strategy() -> impl Strategy<Value = (usize, &'static str)> {
    prop_oneof![
        Just((1, "5.1")),
        Just((1, "7.1")),
        Just((1, "5.1.2")),
        Just((1, "5.1.4")),
        Just((1, "7.1.4")),
        Just((2, "5.1.4")),
        Just((2, "7.1.4")),
        Just((2, "9.1.4")),
        Just((2, "9.1.6")),
        Just((3, "9.1.6")),
    ]
}

fn config_strategy() -> impl Strategy<Value = AmbisonicsDecoderConfig> {
    (
        valid_order_and_layout_strategy(),
        any::<bool>(),
        any::<bool>(),
        prop_oneof![Just("mode_matching"), Just("allrad")],
    )
        .prop_map(
            |((order, target_layout), max_re_weighting, dual_band, algorithm)| {
                AmbisonicsDecoderConfig {
                    order,
                    target_layout: target_layout.to_owned(),
                    max_re_weighting,
                    dual_band,
                    algorithm: algorithm.to_owned(),
                }
            },
        )
}

fn deterministic_hoa_input(frames: usize, channels: usize, seed: u64, scale: f32) -> Vec<f32> {
    let mut state = seed.wrapping_add(0xD1B5_4A32_D192_ED03);
    let mut buf = Vec::with_capacity(frames * channels);
    for _ in 0..(frames * channels) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let unit = ((state >> 40) as f32) / ((1u32 << 24) as f32) * 2.0 - 1.0;
        buf.push(unit * scale);
    }
    buf
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn finite_output_across_configs(
        config in config_strategy(),
        seed in any::<u64>(),
        scale in 0.0f32..=1.0f32,
    ) {
        let mut plugin = AmbisonicsDecoderPlugin::new(&config).unwrap();
        plugin.initialize(SR).unwrap();

        let in_ch = plugin.input_channels();
        let out_ch = plugin.output_channels();
        prop_assert_eq!(in_ch, (config.order + 1) * (config.order + 1));

        let input = deterministic_hoa_input(FRAMES, in_ch, seed, scale);
        let mut output = vec![0.0f32; FRAMES * out_ch];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "ambisonics decoder produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        config in config_strategy(),
        seed in any::<u64>(),
    ) {
        let mut plugin = AmbisonicsDecoderPlugin::new(&config).unwrap();
        plugin.initialize(SR).unwrap();

        let in_ch = plugin.input_channels();
        let out_ch = plugin.output_channels();
        let input = deterministic_hoa_input(FRAMES, in_ch, seed, 0.75);
        let ctx = ProcessContext::new(SR, FRAMES);

        let mut out1 = vec![0.0f32; FRAMES * out_ch];
        plugin.process(&input, &mut out1, &ctx).unwrap();

        let mut extra = vec![0.0f32; FRAMES * out_ch];
        plugin.process(&input, &mut extra, &ctx).unwrap();

        plugin.reset();
        let mut out2 = vec![0.0f32; FRAMES * out_ch];
        plugin.process(&input, &mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2, "output after reset() differed from fresh state");
    }

    #[test]
    fn silence_in_produces_zero_out(config in config_strategy()) {
        let mut plugin = AmbisonicsDecoderPlugin::new(&config).unwrap();
        plugin.initialize(SR).unwrap();

        let in_ch = plugin.input_channels();
        let out_ch = plugin.output_channels();
        let input = vec![0.0f32; FRAMES * in_ch];
        let mut output = vec![1.0f32; FRAMES * out_ch];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            output.iter().all(|&s| s == 0.0),
            "silence input produced non-zero output: max={}",
            output.iter().copied().map(f32::abs).fold(0.0f32, f32::max)
        );
    }

    #[test]
    fn linear_scaling_homogeneity(
        config in config_strategy(),
        seed in any::<u64>(),
        gain in -0.9f32..=0.9f32,
    ) {
        let mut plugin = AmbisonicsDecoderPlugin::new(&config).unwrap();
        plugin.initialize(SR).unwrap();

        let in_ch = plugin.input_channels();
        let out_ch = plugin.output_channels();
        let input = deterministic_hoa_input(FRAMES, in_ch, seed, 0.5);
        let scaled_input: Vec<f32> = input.iter().map(|&x| x * gain).collect();
        let ctx = ProcessContext::new(SR, FRAMES);

        let mut out_base = vec![0.0f32; FRAMES * out_ch];
        plugin.process(&input, &mut out_base, &ctx).unwrap();

        plugin.reset();
        let mut out_scaled = vec![0.0f32; FRAMES * out_ch];
        plugin.process(&scaled_input, &mut out_scaled, &ctx).unwrap();

        for (i, (&got, &base)) in out_scaled.iter().zip(out_base.iter()).enumerate() {
            let expected = base * gain;
            prop_assert!(
                (got - expected).abs() < 1e-4,
                "linearity violated at sample {i}: got {got}, expected {expected}"
            );
        }
    }

    #[test]
    fn parameter_readback_matches_config(config in config_strategy()) {
        let plugin = AmbisonicsDecoderPlugin::new(&config).unwrap();

        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("order")),
            Some(ParameterValue::Int(config.order as i32))
        );
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("max_re_weighting")),
            Some(ParameterValue::Bool(config.max_re_weighting))
        );
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("dual_band")),
            Some(ParameterValue::Bool(config.dual_band))
        );
        let expected_algo = i32::from(config.algorithm != "mode_matching");
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("algorithm")),
            Some(ParameterValue::Int(expected_algo))
        );
    }
}

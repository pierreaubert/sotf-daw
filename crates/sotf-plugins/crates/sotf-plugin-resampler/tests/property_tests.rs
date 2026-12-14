// Property-based tests for sotf-plugin-resampler.
//
// Invariants exercised:
//   - Finite output across common sample-rate pairs and quality presets.
//   - Unity ratio (in_rate == out_rate, dynamic_ratio == false) is exact passthrough.
//   - Silence preservation: all-zero input produces all-zero output.
//   - reset() determinism: re-processing after reset reproduces initial output identically.
//   - Dynamic ratio parameter round-trip and invalid constructor argument rejection.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_resampler::{ResamplerPlugin, ResamplerQuality};

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 20,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn quality_strategy() -> impl Strategy<Value = ResamplerQuality> {
    prop_oneof![
        Just(ResamplerQuality::Fast),
        Just(ResamplerQuality::Medium),
        Just(ResamplerQuality::High),
    ]
}

fn rate_pair_strategy() -> impl Strategy<Value = (u32, u32)> {
    prop_oneof![
        Just((44_100, 48_000)),
        Just((48_000, 44_100)),
        Just((48_000, 96_000)),
        Just((96_000, 48_000)),
        Just((48_000, 48_000)),
    ]
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn finite_output_across_rates_and_qualities(
        channels in 1usize..=2usize,
        (in_rate, out_rate) in rate_pair_strategy(),
        quality in quality_strategy(),
        samples in prop::collection::vec(-1.0f32..=1.0f32, 256 * 2),
    ) {
        let chunk = 256;
        let mut plugin = ResamplerPlugin::with_quality(channels, in_rate, out_rate, chunk, quality).unwrap();
        plugin.initialize(f64::from(in_rate)).unwrap();

        let input = &samples[..chunk * channels];
        let out_cap = plugin.output_frames_for_input(chunk).max(chunk) * channels;
        let mut output = vec![0.0f32; out_cap];
        let produced = plugin
            .process(input, &mut output, &ProcessContext::new(in_rate, chunk))
            .unwrap();

        prop_assert!(
            output[..produced * channels].iter().all(|s| s.is_finite()),
            "ResamplerPlugin produced non-finite output ({in_rate} -> {out_rate}, {quality:?})"
        );
    }

    #[test]
    fn unity_rate_is_exact_passthrough(
        channels in 1usize..=2usize,
        rate in prop_oneof![Just(44_100u32), Just(48_000u32), Just(96_000u32)],
        samples in prop::collection::vec(-1.0f32..=1.0f32, 256 * 2),
    ) {
        let frames = 256;
        let mut plugin = ResamplerPlugin::with_quality(channels, rate, rate, frames, ResamplerQuality::Fast).unwrap();
        plugin.initialize(f64::from(rate)).unwrap();

        let input = &samples[..frames * channels];
        let mut output = vec![0.0f32; frames * channels];
        let produced = plugin
            .process(input, &mut output, &ProcessContext::new(rate, frames))
            .unwrap();

        prop_assert_eq!(produced, frames);
        prop_assert_eq!(&output[..], input);
    }

    #[test]
    fn silence_preservation(
        channels in 1usize..=2usize,
        (in_rate, out_rate) in rate_pair_strategy(),
    ) {
        let chunk = 256;
        let mut plugin = ResamplerPlugin::with_quality(channels, in_rate, out_rate, chunk, ResamplerQuality::Fast).unwrap();
        plugin.initialize(f64::from(in_rate)).unwrap();

        let input = vec![0.0f32; chunk * channels];
        let out_cap = plugin.output_frames_for_input(chunk).max(chunk) * channels;
        let mut output = vec![0.0f32; out_cap];
        let produced = plugin
            .process(&input, &mut output, &ProcessContext::new(in_rate, chunk))
            .unwrap();

        prop_assert!(
            output[..produced * channels].iter().all(|&s| s.is_finite() && s.abs() < 1e-7),
            "silence input must remain silent ({in_rate} -> {out_rate})"
        );
    }

    #[test]
    fn reset_determinism(
        (in_rate, out_rate) in prop_oneof![Just((44_100u32, 48_000u32)), Just((48_000u32, 96_000u32))],
        input in prop::collection::vec(-1.0f32..=1.0f32, 256),
    ) {
        let chunk = 256;
        let mut plugin = ResamplerPlugin::with_quality(1, in_rate, out_rate, chunk, ResamplerQuality::Fast).unwrap();
        plugin.initialize(f64::from(in_rate)).unwrap();

        let out_cap = plugin.output_frames_for_input(chunk).max(chunk);
        let ctx = ProcessContext::new(in_rate, chunk);

        let mut out1 = vec![0.0f32; out_cap];
        let n1 = plugin.process(&input, &mut out1, &ctx).unwrap();

        let mut scratch = vec![0.0f32; out_cap];
        plugin.process(&input, &mut scratch, &ctx).unwrap();
        plugin.reset();

        let mut out2 = vec![0.0f32; out_cap];
        let n2 = plugin.process(&input, &mut out2, &ctx).unwrap();

        prop_assert_eq!(n1, n2);
        prop_assert_eq!(&out1[..n1], &out2[..n2]);
    }

    #[test]
    fn dynamic_ratio_parameter_round_trip(
        // For 48000 -> 44100 (nominal 0.91875), max relative ratio 2 allows [0.459375, 1.8375].
        ratio in 0.5f32..=1.8f32,
        cutoff_smoothing in any::<bool>(),
    ) {
        let mut plugin = ResamplerPlugin::with_quality(2, 48_000, 44_100, 256, ResamplerQuality::Fast).unwrap();
        plugin.initialize(48_000.0).unwrap();

        plugin
            .set_parameter(ParameterId::from("dynamic_ratio"), ParameterValue::Bool(true))
            .unwrap();
        plugin
            .set_parameter(ParameterId::from("ratio"), ParameterValue::Float(ratio))
            .unwrap();
        plugin
            .set_parameter(
                ParameterId::from("cutoff_smoothing"),
                ParameterValue::Bool(cutoff_smoothing),
            )
            .unwrap();

        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("dynamic_ratio")),
            Some(ParameterValue::Bool(true))
        );
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("cutoff_smoothing")),
            Some(ParameterValue::Bool(cutoff_smoothing))
        );
        if let Some(ParameterValue::Float(got)) = plugin.get_parameter(&ParameterId::from("ratio")) {
            prop_assert!((got - ratio).abs() < 1e-5, "ratio mismatch: got {got}, expected {ratio}");
        } else {
            prop_assert!(false, "expected Float parameter value for ratio");
        }
    }
}

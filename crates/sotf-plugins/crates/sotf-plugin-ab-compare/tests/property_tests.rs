// Property-based tests for sotf-plugin-ab-compare.
//
// Invariants exercised:
//   - Finite output for randomized valid parameters and finite inputs in [-1, 1].
//   - Bypass passes input through unchanged.
//   - Difference mode with identical paths (A == B) cancels to zero.
//   - Silence preservation: all-zero input produces all-zero output.
//   - reset() determinism: re-processing after reset matches a fresh instance.
//   - set_parameter / get_parameter round-trip and params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_ab_compare::{ABComparePlugin, ABComparePluginParams, MixMode, params::Params};

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn stereo_signal_strategy(frames: usize) -> impl Strategy<Value = Vec<f32>> {
    prop::collection::vec(-1.0f32..=1.0f32, frames * 2)
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn finite_output_randomized_params(
        input in stereo_signal_strategy(128),
        mix in -1.0f32..=1.0f32,
        binary_mode in any::<bool>(),
        selected_path in 0i32..=1i32,
        bypass in any::<bool>(),
        auto_gain_enabled in any::<bool>(),
        max_auto_gain_db in 0.0f32..=24.0f32,
        phase_invert_a in any::<bool>(),
        phase_invert_b in any::<bool>(),
        difference_mode in any::<bool>(),
        band_low in 20.0f32..=2000.0f32,
        band_high in 4000.0f32..=20000.0f32,
    ) {
        let params = ABComparePluginParams {
            mix_mode: if binary_mode { MixMode::Binary } else { MixMode::Potentiometer },
            mix,
            selected_path,
            bypass,
            auto_gain_enabled,
            max_auto_gain_db,
            phase_invert_a,
            phase_invert_b,
            difference_mode,
            band_mask_low_hz: band_low,
            band_mask_high_hz: band_high,
            ..ABComparePluginParams::default()
        };
        let mut plugin = ABComparePlugin::from_params(2, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let mut output = vec![0.0f32; input.len()];
        let ctx = ProcessContext::new(48_000, 128);
        plugin.process(&input, &mut output, &ctx).unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "ABComparePlugin produced non-finite output"
        );
    }

    #[test]
    fn bypass_is_exact_passthrough(
        input in stereo_signal_strategy(128),
        mix in -1.0f32..=1.0f32,
        phase_invert_a in any::<bool>(),
        difference_mode in any::<bool>(),
    ) {
        let params = ABComparePluginParams {
            mix,
            bypass: true,
            auto_gain_enabled: false,
            phase_invert_a,
            difference_mode,
            ..ABComparePluginParams::default()
        };
        let mut plugin = ABComparePlugin::from_params(2, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let mut output = vec![0.0f32; input.len()];
        let ctx = ProcessContext::new(48_000, 128);
        plugin.process(&input, &mut output, &ctx).unwrap();

        for (i, (&inp, &out)) in input.iter().zip(output.iter()).enumerate() {
            prop_assert!(
                (out - inp).abs() < 1e-5,
                "bypass mismatch at sample {i}: got {out}, expected {inp}"
            );
        }
    }

    #[test]
    fn difference_mode_identical_paths_cancels(
        input in stereo_signal_strategy(128),
        invert_both in any::<bool>(),
    ) {
        let params = ABComparePluginParams {
            bypass: false,
            auto_gain_enabled: false,
            phase_invert_a: invert_both,
            phase_invert_b: invert_both,
            difference_mode: true,
            ..ABComparePluginParams::default()
        };
        let mut plugin = ABComparePlugin::from_params(2, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let mut output = vec![0.0f32; input.len()];
        let ctx = ProcessContext::new(48_000, 128);
        plugin.process(&input, &mut output, &ctx).unwrap();

        for (i, &out) in output.iter().enumerate() {
            prop_assert!(
                out.abs() < 1e-5,
                "difference of identical paths should cancel at sample {i}: got {out}"
            );
        }
    }

    #[test]
    fn silence_preservation(
        mix in -1.0f32..=1.0f32,
        auto_gain_enabled in any::<bool>(),
        difference_mode in any::<bool>(),
    ) {
        let params = ABComparePluginParams {
            mix,
            auto_gain_enabled,
            difference_mode,
            ..ABComparePluginParams::default()
        };
        let mut plugin = ABComparePlugin::from_params(2, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let input = vec![0.0f32; 256];
        let mut output = vec![0.0f32; 256];
        let ctx = ProcessContext::new(48_000, 128);
        plugin.process(&input, &mut output, &ctx).unwrap();

        prop_assert!(
            output.iter().all(|&s| s == 0.0),
            "silence input must produce silent output"
        );
    }

    #[test]
    fn reset_determinism(
        input in stereo_signal_strategy(128),
        mix in -1.0f32..=1.0f32,
        band_low in 40.0f32..=1000.0f32,
        band_high in 4000.0f32..=18000.0f32,
    ) {
        let params = ABComparePluginParams {
            mix,
            auto_gain_enabled: false,
            band_mask_low_hz: band_low,
            band_mask_high_hz: band_high,
            ..ABComparePluginParams::default()
        };
        let mut plugin = ABComparePlugin::from_params(2, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let ctx = ProcessContext::new(48_000, 128);
        let mut out1 = vec![0.0f32; input.len()];
        plugin.process(&input, &mut out1, &ctx).unwrap();

        // Advance internal filter state further, then reset.
        let mut scratch = vec![0.0f32; input.len()];
        plugin.process(&input, &mut scratch, &ctx).unwrap();
        plugin.reset();

        let mut out2 = vec![0.0f32; input.len()];
        plugin.process(&input, &mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2);
    }

    #[test]
    fn parameter_round_trip(
        mix in -1.0f32..=1.0f32,
        bypass in any::<bool>(),
        phase_invert_a in any::<bool>(),
        phase_invert_b in any::<bool>(),
        difference_mode in any::<bool>(),
        max_auto_gain_db in 0.0f32..=24.0f32,
    ) {
        let mut plugin = ABComparePlugin::new(2).unwrap();
        plugin.initialize(48_000.0).unwrap();

        plugin.set_parameter(ParameterId::from("mix"), ParameterValue::Float(mix)).unwrap();
        plugin.set_parameter(ParameterId::from("bypass"), ParameterValue::Bool(bypass)).unwrap();
        plugin.set_parameter(ParameterId::from("phase_invert_a"), ParameterValue::Bool(phase_invert_a)).unwrap();
        plugin.set_parameter(ParameterId::from("phase_invert_b"), ParameterValue::Bool(phase_invert_b)).unwrap();
        plugin.set_parameter(ParameterId::from("difference_mode"), ParameterValue::Bool(difference_mode)).unwrap();
        plugin.set_parameter(ParameterId::from("max_auto_gain_db"), ParameterValue::Float(max_auto_gain_db)).unwrap();

        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("mix")), Some(ParameterValue::Float(mix)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("bypass")), Some(ParameterValue::Bool(bypass)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("phase_invert_a")), Some(ParameterValue::Bool(phase_invert_a)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("phase_invert_b")), Some(ParameterValue::Bool(phase_invert_b)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("difference_mode")), Some(ParameterValue::Bool(difference_mode)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("max_auto_gain_db")), Some(ParameterValue::Float(max_auto_gain_db)));
    }

    #[test]
    fn params_serde_round_trip(
        mix in -1.0f64..=1.0f64,
        mix_mode in 0usize..=1usize,
        selected_path in 0usize..=1usize,
        bypass in any::<bool>(),
        auto_gain_enabled in any::<bool>(),
        loudness_type in 0usize..=1usize,
        max_auto_gain_db in 0.0f64..=24.0f64,
        gain_smoothing_ms in 1.0f64..=500.0f64,
        mix_transition_ms in 1.0f64..=500.0f64,
        phase_invert_a in any::<bool>(),
        phase_invert_b in any::<bool>(),
        difference_mode in any::<bool>(),
    ) {
        let original = Params {
            mix,
            mix_mode,
            selected_path,
            bypass,
            auto_gain_enabled,
            loudness_type,
            max_auto_gain_db,
            gain_smoothing_ms,
            mix_transition_ms,
            phase_invert_a,
            phase_invert_b,
            difference_mode,
            band_mask_low_hz: 20.0,
            band_mask_high_hz: 20_000.0,
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert!((original.mix - restored.mix).abs() < 1e-12);
        prop_assert_eq!(original.mix_mode, restored.mix_mode);
        prop_assert_eq!(original.selected_path, restored.selected_path);
        prop_assert_eq!(original.bypass, restored.bypass);
        prop_assert_eq!(original.auto_gain_enabled, restored.auto_gain_enabled);
        prop_assert_eq!(original.loudness_type, restored.loudness_type);
        prop_assert_eq!(original.phase_invert_a, restored.phase_invert_a);
        prop_assert_eq!(original.phase_invert_b, restored.phase_invert_b);
        prop_assert_eq!(original.difference_mode, restored.difference_mode);
    }
}

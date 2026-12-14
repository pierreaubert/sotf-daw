// Property-based tests for sotf-plugin-loudness-compensation.
//
// Invariants exercised:
//   - Finite output across Manual, ISO 226, and Auto modes with randomized valid parameters.
//   - Flat manual gains (0 dB across all bands, auto-gain disabled) pass audio through unchanged.
//   - Silence preservation: all-zero input produces exact zero output.
//   - reset() determinism: re-processing after reset reproduces initial output identically.
//   - Parameter round-trip and params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_loudness_compensation::{
    LoudnessCompensationPlugin, LoudnessCompensationPluginParams, params::Params,
};

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn finite_output_all_modes(
        channels in 1usize..=2usize,
        mode in 0usize..=2usize,
        low_freq in 20.0f32..=500.0f32,
        low_gain in -20.0f32..=20.0f32,
        high_freq in 2000.0f32..=20000.0f32,
        high_gain in -20.0f32..=20.0f32,
        mid_enabled in any::<bool>(),
        mid_freq in 500.0f32..=8000.0f32,
        mid_gain in -20.0f32..=20.0f32,
        mid_q in 0.1f32..=5.0f32,
        playback_level_db in 40.0f32..=90.0f32,
        reference_level_db in 60.0f32..=100.0f32,
        playback_volume_db in -80.0f32..=0.0f32,
        headroom_normalized in any::<bool>(),
        samples in prop::collection::vec(-1.0f32..=1.0f32, 128 * 2),
    ) {
        let params = LoudnessCompensationPluginParams {
            low_freq,
            low_gain,
            high_freq,
            high_gain,
            mid_enabled,
            mid_freq,
            mid_gain,
            mid_q,
            auto_gain_enabled: false,
            auto_gain_position: "disabled".to_string(),
            mode,
            playback_level_db,
            reference_level_db,
            playback_volume_db,
            headroom_normalized,
            auto_calibrated: mode == 2,
            ..LoudnessCompensationPluginParams::default()
        };
        let mut plugin = LoudnessCompensationPlugin::from_params(channels, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let frames = 128;
        let mut buf = samples[..frames * channels].to_vec();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "LoudnessCompensationPlugin produced non-finite output in mode {mode}"
        );
    }

    #[test]
    fn flat_manual_gains_is_passthrough(
        low_freq in 20.0f32..=500.0f32,
        high_freq in 2000.0f32..=18000.0f32,
        mid_freq in 500.0f32..=8000.0f32,
        mid_q in 0.2f32..=4.0f32,
        input in prop::collection::vec(-1.0f32..=1.0f32, 128),
    ) {
        let params = LoudnessCompensationPluginParams {
            low_freq,
            low_gain: 0.0,
            high_freq,
            high_gain: 0.0,
            mid_enabled: true,
            mid_freq,
            mid_gain: 0.0,
            mid_q,
            auto_gain_enabled: false,
            auto_gain_position: "disabled".to_string(),
            mode: 0,
            headroom_normalized: false,
            ..LoudnessCompensationPluginParams::default()
        };
        let mut plugin = LoudnessCompensationPlugin::from_params(1, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let mut buf = input.clone();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 128))
            .unwrap();

        for (i, (&inp, &out)) in input.iter().zip(buf.iter()).enumerate() {
            prop_assert!(
                (out - inp).abs() < 1e-4,
                "0 dB loudness compensation should pass through at sample {i}: got {out}, expected {inp}"
            );
        }
    }

    #[test]
    fn silence_preservation(
        mode in 0usize..=2usize,
        low_gain in -20.0f32..=20.0f32,
        high_gain in -20.0f32..=20.0f32,
        playback_level_db in 40.0f32..=90.0f32,
    ) {
        let params = LoudnessCompensationPluginParams {
            low_gain,
            high_gain,
            auto_gain_enabled: false,
            auto_gain_position: "disabled".to_string(),
            mode,
            playback_level_db,
            auto_calibrated: mode == 2,
            ..LoudnessCompensationPluginParams::default()
        };
        let mut plugin = LoudnessCompensationPlugin::from_params(2, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let mut buf = vec![0.0f32; 256];
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 128))
            .unwrap();

        prop_assert!(buf.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn reset_determinism(
        mode in 0usize..=1usize,
        low_gain in -12.0f32..=12.0f32,
        high_gain in -12.0f32..=12.0f32,
        input in prop::collection::vec(-1.0f32..=1.0f32, 128),
    ) {
        let params = LoudnessCompensationPluginParams {
            low_gain,
            high_gain,
            auto_gain_enabled: false,
            auto_gain_position: "disabled".to_string(),
            mode,
            ..LoudnessCompensationPluginParams::default()
        };
        let mut plugin = LoudnessCompensationPlugin::from_params(1, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let ctx = ProcessContext::new(48_000, 128);
        let mut out1 = input.clone();
        plugin.process_in_place(&mut out1, &ctx).unwrap();

        let mut scratch = input.clone();
        plugin.process_in_place(&mut scratch, &ctx).unwrap();
        plugin.reset();

        let mut out2 = input;
        plugin.process_in_place(&mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2);
    }

    #[test]
    fn parameter_round_trip(
        low_freq in 20.0f32..=500.0f32,
        low_gain in -20.0f32..=20.0f32,
        high_freq in 2000.0f32..=20000.0f32,
        high_gain in -20.0f32..=20.0f32,
        mid_freq in 500.0f32..=8000.0f32,
        mid_gain in -20.0f32..=20.0f32,
        mid_q in 0.1f32..=5.0f32,
        playback_level_db in 40.0f32..=90.0f32,
        reference_level_db in 60.0f32..=100.0f32,
    ) {
        let mut plugin = LoudnessCompensationPlugin::from_params(
            2,
            LoudnessCompensationPluginParams::default(),
        )
        .unwrap();
        plugin.initialize(48_000.0).unwrap();

        plugin.parametric_set_parameter(ParameterId::from("low_freq"), ParameterValue::Float(low_freq)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("low_gain"), ParameterValue::Float(low_gain)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("high_freq"), ParameterValue::Float(high_freq)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("high_gain"), ParameterValue::Float(high_gain)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("mid_freq"), ParameterValue::Float(mid_freq)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("mid_gain"), ParameterValue::Float(mid_gain)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("mid_q"), ParameterValue::Float(mid_q)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("playback_level_db"), ParameterValue::Float(playback_level_db)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("reference_level_db"), ParameterValue::Float(reference_level_db)).unwrap();

        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("low_freq")), Some(ParameterValue::Float(low_freq)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("low_gain")), Some(ParameterValue::Float(low_gain)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("high_freq")), Some(ParameterValue::Float(high_freq)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("high_gain")), Some(ParameterValue::Float(high_gain)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("mid_freq")), Some(ParameterValue::Float(mid_freq)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("mid_gain")), Some(ParameterValue::Float(mid_gain)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("mid_q")), Some(ParameterValue::Float(mid_q)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("playback_level_db")), Some(ParameterValue::Float(playback_level_db)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("reference_level_db")), Some(ParameterValue::Float(reference_level_db)));
    }

    #[test]
    fn params_serde_round_trip(
        low_freq in 20.0f64..=500.0f64,
        low_gain in -20.0f64..=20.0f64,
        high_freq in 2000.0f64..=20000.0f64,
        high_gain in -20.0f64..=20.0f64,
        mode in 0usize..=2usize,
        playback_level_db in 40.0f64..=90.0f64,
        reference_level_db in 60.0f64..=100.0f64,
        headroom_normalized in any::<bool>(),
    ) {
        let original = Params {
            low_freq,
            low_gain,
            high_freq,
            high_gain,
            mode,
            playback_level_db,
            reference_level_db,
            headroom_normalized,
            ..Params::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert!((original.low_freq - restored.low_freq).abs() < 1e-12);
        prop_assert!((original.low_gain - restored.low_gain).abs() < 1e-12);
        prop_assert!((original.high_freq - restored.high_freq).abs() < 1e-12);
        prop_assert!((original.high_gain - restored.high_gain).abs() < 1e-12);
        prop_assert_eq!(original.mode, restored.mode);
        prop_assert!((original.playback_level_db - restored.playback_level_db).abs() < 1e-12);
        prop_assert!((original.reference_level_db - restored.reference_level_db).abs() < 1e-12);
        prop_assert_eq!(original.headroom_normalized, restored.headroom_normalized);
    }
}

// Property-based tests for sotf-plugin-hiss-reducer.
//
// Invariants exercised:
//   - Finite output in both time-domain and spectral (STFT) modes across randomized parameters.
//   - Silence preservation: all-zero input remains silent in both modes.
//   - Disabled (bypass) time-domain mode passes signal through unchanged.
//   - reset() determinism in both time-domain and spectral modes.
//   - Parameter round-trip and params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_hiss_reducer::{HissReducerPlugin, HissReducerPluginParams, params::Params};

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 20,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn finite_output_time_domain_and_spectral(
        channels in 1usize..=2usize,
        enabled in any::<bool>(),
        threshold_db in -60.0f32..=-10.0f32,
        frequency_hz in 1000.0f32..=16000.0f32,
        strength in 0.0f32..=1.0f32,
        spectral_mode in any::<bool>(),
        curve_low in 0.0f32..=1.0f32,
        curve_mid in 0.0f32..=1.0f32,
        curve_high in 0.0f32..=1.0f32,
        link_mode in 0i32..=1i32,
        transient_guard in any::<bool>(),
        samples in prop::collection::vec(-1.0f32..=1.0f32, 512 * 2),
    ) {
        let params = HissReducerPluginParams {
            enabled,
            threshold_db,
            frequency_hz,
            strength,
            spectral_mode,
            curve_low,
            curve_mid,
            curve_high,
            link_mode,
            transient_guard,
            ..HissReducerPluginParams::default()
        };
        let mut plugin = HissReducerPlugin::try_from_params_at_sample_rate(channels, 48_000.0, params).unwrap();
        plugin.initialize(48_000.0).unwrap();
        let frames = 512;
        let mut buf = samples[..frames * channels].to_vec();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "HissReducerPlugin produced non-finite output (spectral_mode={spectral_mode})"
        );
    }

    #[test]
    fn disabled_time_domain_is_passthrough(
        threshold_db in -60.0f32..=-10.0f32,
        strength in 0.0f32..=1.0f32,
        input in prop::collection::vec(-1.0f32..=1.0f32, 256),
    ) {
        let params = HissReducerPluginParams {
            enabled: false,
            threshold_db,
            strength,
            spectral_mode: false,
            ..HissReducerPluginParams::default()
        };
        let mut plugin = HissReducerPlugin::try_from_params_at_sample_rate(1, 48_000.0, params).unwrap();
        plugin.initialize(48_000.0).unwrap();
        let mut buf = input.clone();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 256))
            .unwrap();

        for (i, (&inp, &out)) in input.iter().zip(buf.iter()).enumerate() {
            prop_assert!(
                (out - inp).abs() < 1e-6,
                "disabled time-domain passthrough mismatch at sample {i}: got {out}, expected {inp}"
            );
        }
    }

    #[test]
    fn silence_preservation(
        spectral_mode in any::<bool>(),
        threshold_db in -60.0f32..=-10.0f32,
        strength in 0.0f32..=1.0f32,
        transient_guard in any::<bool>(),
    ) {
        let params = HissReducerPluginParams {
            enabled: true,
            threshold_db,
            strength,
            spectral_mode,
            transient_guard,
            ..HissReducerPluginParams::default()
        };
        let mut plugin = HissReducerPlugin::try_from_params_at_sample_rate(2, 48_000.0, params).unwrap();
        plugin.initialize(48_000.0).unwrap();
        let mut buf = vec![0.0f32; 512 * 2];
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 512))
            .unwrap();

        prop_assert!(
            buf.iter().all(|&s| s.is_finite() && s.abs() < 1e-6),
            "silence input must remain silent (spectral_mode={spectral_mode})"
        );
    }

    #[test]
    fn reset_determinism(
        spectral_mode in any::<bool>(),
        strength in 0.0f32..=1.0f32,
        input in prop::collection::vec(-1.0f32..=1.0f32, 512),
    ) {
        let params = HissReducerPluginParams {
            enabled: true,
            strength,
            spectral_mode,
            ..HissReducerPluginParams::default()
        };
        let mut plugin = HissReducerPlugin::try_from_params_at_sample_rate(1, 48_000.0, params).unwrap();
        plugin.initialize(48_000.0).unwrap();
        let ctx = ProcessContext::new(48_000, 512);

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
        enabled in any::<bool>(),
        threshold_db in -60.0f32..=-10.0f32,
        frequency_hz in 1000.0f32..=16000.0f32,
        strength in 0.0f32..=1.0f32,
        curve_low in 0.0f32..=1.0f32,
        curve_mid in 0.0f32..=1.0f32,
        curve_high in 0.0f32..=1.0f32,
        link_mode in 0i32..=1i32,
        transient_guard in any::<bool>(),
    ) {
        let mut plugin = HissReducerPlugin::new(2);
        plugin.initialize(48_000.0).unwrap();

        plugin.parametric_set_parameter(ParameterId::from("enabled"), ParameterValue::Bool(enabled)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("threshold_db"), ParameterValue::Float(threshold_db)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("frequency_hz"), ParameterValue::Float(frequency_hz)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("strength"), ParameterValue::Float(strength)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("curve_low"), ParameterValue::Float(curve_low)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("curve_mid"), ParameterValue::Float(curve_mid)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("curve_high"), ParameterValue::Float(curve_high)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("link_mode"), ParameterValue::Int(link_mode)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("transient_guard"), ParameterValue::Bool(transient_guard)).unwrap();

        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("enabled")), Some(ParameterValue::Bool(enabled)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("threshold_db")), Some(ParameterValue::Float(threshold_db)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("frequency_hz")), Some(ParameterValue::Float(frequency_hz)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("strength")), Some(ParameterValue::Float(strength)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("curve_low")), Some(ParameterValue::Float(curve_low)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("curve_mid")), Some(ParameterValue::Float(curve_mid)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("curve_high")), Some(ParameterValue::Float(curve_high)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("link_mode")), Some(ParameterValue::Int(link_mode)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("transient_guard")), Some(ParameterValue::Bool(transient_guard)));
    }

    #[test]
    fn params_serde_round_trip(
        enabled in any::<bool>(),
        threshold_db in -60.0f64..=-10.0f64,
        frequency_hz in 1000.0f64..=16000.0f64,
        strength in 0.0f64..=1.0f64,
        spectral_mode in any::<bool>(),
        link_mode in 0i32..=1i32,
        transient_guard in any::<bool>(),
    ) {
        let original = Params {
            enabled,
            threshold_db,
            frequency_hz,
            strength,
            spectral_mode,
            link_mode,
            transient_guard,
            ..Params::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(original.enabled, restored.enabled);
        prop_assert!((original.threshold_db - restored.threshold_db).abs() < 1e-12);
        prop_assert!((original.frequency_hz - restored.frequency_hz).abs() < 1e-12);
        prop_assert!((original.strength - restored.strength).abs() < 1e-12);
        prop_assert_eq!(original.spectral_mode, restored.spectral_mode);
        prop_assert_eq!(original.link_mode, restored.link_mode);
        prop_assert_eq!(original.transient_guard, restored.transient_guard);
    }
}

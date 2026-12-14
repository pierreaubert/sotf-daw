// Property-based tests for sotf-plugin-denoiser.
//
// Invariants exercised:
//   - Finite output for randomized valid parameters and finite inputs in [-1, 1]
//     (in both low-latency and standard FFT modes).
//   - Silence preservation: all-zero input produces all-zero output.
//   - reset() determinism: re-processing after reset reproduces initial output.
//   - Parameter round-trip and params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_denoiser::{DenoiserPlugin, DenoiserPluginParams, params::Params};

fn fft_config() -> ProptestConfig {
    ProptestConfig {
        cases: 20,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(fft_config())]

    #[test]
    fn finite_output_low_latency_randomized(
        input in prop::collection::vec(-1.0f32..=1.0f32, 1024),
        reduction_db in 0.0f32..=40.0f32,
        floor_db in -60.0f32..=-10.0f32,
        smoothing in 0.0f32..=0.99f32,
        transparency in 0.0f32..=1.0f32,
        dd_enabled in any::<bool>(),
        spectral_sub_enabled in any::<bool>(),
        psychoacoustic_masking in any::<bool>(),
        audition_residual in any::<bool>(),
        curve_low in 0.0f32..=1.0f32,
        curve_mid in 0.0f32..=1.0f32,
        curve_high in 0.0f32..=1.0f32,
    ) {
        let params = DenoiserPluginParams {
            reduction_db,
            floor_db,
            smoothing,
            low_latency: true,
            transparency,
            dd_enabled,
            spectral_sub_enabled,
            psychoacoustic_masking,
            audition_residual,
            curve_low,
            curve_mid,
            curve_high,
            ..DenoiserPluginParams::default()
        };
        let mut plugin = DenoiserPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let mut buf = input;
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 1024))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "DenoiserPlugin (low_latency) produced non-finite output"
        );
    }

    #[test]
    fn finite_output_standard_fft_stereo(
        input in prop::collection::vec(-1.0f32..=1.0f32, 1024 * 2),
        reduction_db in 0.0f32..=40.0f32,
        spatial_denoise in any::<bool>(),
        harmonic_percussive in any::<bool>(),
        polyphonic_detection in any::<bool>(),
    ) {
        let params = DenoiserPluginParams {
            reduction_db,
            low_latency: false,
            spatial_denoise,
            harmonic_percussive,
            polyphonic_detection,
            ..DenoiserPluginParams::default()
        };
        let mut plugin = DenoiserPlugin::try_from_params(2, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let mut buf = input;
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 1024))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "DenoiserPlugin (standard FFT stereo) produced non-finite output"
        );
    }

    #[test]
    fn silence_preservation(
        reduction_db in 0.0f32..=40.0f32,
        transparency in 0.0f32..=1.0f32,
        audition_residual in any::<bool>(),
    ) {
        let params = DenoiserPluginParams {
            reduction_db,
            low_latency: true,
            transparency,
            audition_residual,
            ..DenoiserPluginParams::default()
        };
        let mut plugin = DenoiserPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let mut buf = vec![0.0f32; 1024];
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 1024))
            .unwrap();

        prop_assert!(
            buf.iter().all(|&s| s.is_finite() && s.abs() < 1e-6),
            "silence input must remain silent"
        );
    }

    #[test]
    fn reset_determinism(
        input in prop::collection::vec(-1.0f32..=1.0f32, 1024),
        reduction_db in 0.0f32..=40.0f32,
    ) {
        let params = DenoiserPluginParams {
            reduction_db,
            low_latency: true,
            ..DenoiserPluginParams::default()
        };
        let mut plugin = DenoiserPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let ctx = ProcessContext::new(48_000, 1024);
        let mut out1 = input.clone();
        plugin.process_in_place(&mut out1, &ctx).unwrap();

        plugin.reset();
        let mut out2 = input;
        plugin.process_in_place(&mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2);
    }

    #[test]
    fn parameter_round_trip(
        reduction_db in 0.0f32..=40.0f32,
        floor_db in -60.0f32..=-10.0f32,
        smoothing in 0.0f32..=0.99f32,
        transparency in 0.0f32..=1.0f32,
        audition_residual in any::<bool>(),
    ) {
        let mut plugin = DenoiserPlugin::new(1, true);
        plugin.initialize(48_000.0).unwrap();

        plugin.parametric_set_parameter(ParameterId::from("reduction_db"), ParameterValue::Float(reduction_db)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("floor_db"), ParameterValue::Float(floor_db)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("smoothing"), ParameterValue::Float(smoothing)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("transparency"), ParameterValue::Float(transparency)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("audition_residual"), ParameterValue::Bool(audition_residual)).unwrap();

        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("reduction_db")), Some(ParameterValue::Float(reduction_db)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("floor_db")), Some(ParameterValue::Float(floor_db)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("smoothing")), Some(ParameterValue::Float(smoothing)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("transparency")), Some(ParameterValue::Float(transparency)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("audition_residual")), Some(ParameterValue::Bool(audition_residual)));
    }

    #[test]
    fn params_serde_round_trip(
        reduction_db in 0.0f64..=40.0f64,
        floor_db in -60.0f64..=-10.0f64,
        smoothing in 0.0f64..=0.99f64,
        transparency in 0.0f64..=1.0f64,
        low_latency in any::<bool>(),
        audition_residual in any::<bool>(),
    ) {
        let original = Params {
            reduction_db,
            floor_db,
            smoothing,
            transparency,
            low_latency,
            audition_residual,
            ..Params::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert!((original.reduction_db - restored.reduction_db).abs() < 1e-12);
        prop_assert!((original.floor_db - restored.floor_db).abs() < 1e-12);
        prop_assert!((original.smoothing - restored.smoothing).abs() < 1e-12);
        prop_assert!((original.transparency - restored.transparency).abs() < 1e-12);
        prop_assert_eq!(original.low_latency, restored.low_latency);
        prop_assert_eq!(original.audition_residual, restored.audition_residual);
    }
}

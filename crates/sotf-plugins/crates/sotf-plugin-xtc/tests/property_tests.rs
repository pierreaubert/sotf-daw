// Property-based tests for sotf-plugin-xtc.
//
// Invariants exercised:
//   - Finite output for randomized valid synthetic XTC geometry, regularization,
//     head tracking, and model parameters with finite stereo inputs in [-1, 1].
//   - Disabled (bypass) mode passes stereo input through unchanged.
//   - Silence preservation: all-zero input produces silent output.
//   - reset() determinism: re-processing after reset reproduces initial output identically.
//   - Parameter round-trip and XtcPluginParams serde round-trip.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_xtc::{XtcPlugin, XtcPluginParams};

fn xtc_config() -> ProptestConfig {
    ProptestConfig {
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn stereo_input(frames: usize) -> impl Strategy<Value = Vec<f32>> {
    prop::collection::vec(-1.0f32..=1.0f32, frames * 2)
}

proptest! {
    #![proptest_config(xtc_config())]

    #[test]
    fn finite_output_randomized_geometry_and_regularization(
        input in stereo_input(512),
        distance_m in 0.5f32..=10.0f32,
        speaker_angle_deg in 10.0f32..=90.0f32,
        head_radius_m in 0.05f32..=0.12f32,
        head_offset_x in -0.3f32..=0.3f32,
        head_offset_z in -0.3f32..=0.3f32,
        head_yaw_deg in -60.0f32..=60.0f32,
        beta_base in 0.0001f32..=0.1f32,
        max_gain_db in 0.0f32..=24.0f32,
        head_model in 0usize..=1usize,
        spectral_normalization in any::<bool>(),
        auto_gain_enabled in any::<bool>(),
        pinna_model_enabled in any::<bool>(),
        explicit_delay in any::<bool>(),
    ) {
        let params = XtcPluginParams {
            distance_m,
            speaker_angle_deg,
            head_radius_m,
            fft_size: 512,
            beta_base,
            max_gain_db,
            head_model,
            head_offset_x,
            head_offset_z,
            head_yaw_deg,
            spectral_normalization,
            auto_gain_enabled,
            pinna_model_enabled,
            itd_modeling: if explicit_delay {
                "explicit_delay".to_string()
            } else {
                "phase_only".to_string()
            },
            ..XtcPluginParams::default()
        };
        let mut plugin = XtcPlugin::new(params, 48_000.0).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let mut output = vec![0.0f32; input.len()];
        plugin
            .process(&input, &mut output, &ProcessContext::new(48_000, 512))
            .unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "XtcPlugin produced non-finite output"
        );
    }

    #[test]
    fn disabled_is_latency_aligned_passthrough(
        signal in stereo_input(256),
        distance_m in 0.5f32..=5.0f32,
        speaker_angle_deg in 15.0f32..=60.0f32,
    ) {
        let params = XtcPluginParams {
            distance_m,
            speaker_angle_deg,
            fft_size: 512,
            enabled: false,
            auto_gain_enabled: false,
            ..XtcPluginParams::default()
        };
        let mut plugin = XtcPlugin::new(params, 48_000.0).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let latency = plugin.latency_samples();
        let total_frames = latency + 256;
        let mut input = vec![0.0f32; total_frames * 2];
        input[..signal.len()].copy_from_slice(&signal);
        let mut output = vec![0.0f32; total_frames * 2];
        plugin
            .process(&input, &mut output, &ProcessContext::new(48_000, total_frames))
            .unwrap();

        let delayed_out = &output[latency * 2..];
        for (i, (&inp, &out)) in signal.iter().zip(delayed_out.iter()).enumerate() {
            prop_assert!(
                (out - inp).abs() < 1e-6,
                "disabled XTC delayed passthrough mismatch at sample {i}: got {out}, expected {inp}"
            );
        }
    }

    #[test]
    fn silence_preservation(
        distance_m in 0.5f32..=6.0f32,
        speaker_angle_deg in 15.0f32..=60.0f32,
        head_model in 0usize..=1usize,
        auto_gain_enabled in any::<bool>(),
    ) {
        let params = XtcPluginParams {
            distance_m,
            speaker_angle_deg,
            fft_size: 512,
            head_model,
            auto_gain_enabled,
            ..XtcPluginParams::default()
        };
        let mut plugin = XtcPlugin::new(params, 48_000.0).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let input = vec![0.0f32; 512 * 2];
        let mut output = vec![0.0f32; 512 * 2];
        plugin
            .process(&input, &mut output, &ProcessContext::new(48_000, 512))
            .unwrap();

        prop_assert!(
            output.iter().all(|&s| s.is_finite() && s.abs() < 1e-6),
            "silence input must remain silent"
        );
    }

    #[test]
    fn reset_determinism(
        input in stereo_input(512),
        speaker_angle_deg in 15.0f32..=60.0f32,
        head_model in 0usize..=1usize,
    ) {
        let params = XtcPluginParams {
            speaker_angle_deg,
            fft_size: 512,
            head_model,
            auto_gain_enabled: false,
            ..XtcPluginParams::default()
        };
        let mut plugin = XtcPlugin::new(params, 48_000.0).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let ctx = ProcessContext::new(48_000, 512);
        let mut out1 = vec![0.0f32; input.len()];
        plugin.process(&input, &mut out1, &ctx).unwrap();

        let mut scratch = vec![0.0f32; input.len()];
        plugin.process(&input, &mut scratch, &ctx).unwrap();
        plugin.reset();

        let mut out2 = vec![0.0f32; input.len()];
        plugin.process(&input, &mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2);
    }

    #[test]
    fn parameter_round_trip(
        distance_m in 0.5f32..=10.0f32,
        speaker_angle_deg in 10.0f32..=90.0f32,
        head_radius_m in 0.05f32..=0.12f32,
        beta_base in 0.0001f32..=0.1f32,
        enabled in any::<bool>(),
    ) {
        let params = XtcPluginParams {
            fft_size: 512,
            ..XtcPluginParams::default()
        };
        let mut plugin = XtcPlugin::new(params, 48_000.0).unwrap();
        plugin.initialize(48_000.0).unwrap();

        plugin.set_parameter(ParameterId::from("distance_m"), ParameterValue::Float(distance_m)).unwrap();
        plugin.set_parameter(ParameterId::from("speaker_angle_deg"), ParameterValue::Float(speaker_angle_deg)).unwrap();
        plugin.set_parameter(ParameterId::from("head_radius_m"), ParameterValue::Float(head_radius_m)).unwrap();
        plugin.set_parameter(ParameterId::from("beta_base"), ParameterValue::Float(beta_base)).unwrap();
        plugin.set_parameter(ParameterId::from("enabled"), ParameterValue::Bool(enabled)).unwrap();

        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("distance_m")), Some(ParameterValue::Float(distance_m)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("speaker_angle_deg")), Some(ParameterValue::Float(speaker_angle_deg)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("head_radius_m")), Some(ParameterValue::Float(head_radius_m)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("beta_base")), Some(ParameterValue::Float(beta_base)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("enabled")), Some(ParameterValue::Bool(enabled)));
    }

    #[test]
    fn params_serde_round_trip(
        distance_m in 0.5f32..=10.0f32,
        speaker_angle_deg in 10.0f32..=90.0f32,
        head_radius_m in 0.05f32..=0.12f32,
        beta_base in 0.0001f32..=0.1f32,
        head_model in 0usize..=1usize,
        enabled in any::<bool>(),
        spectral_normalization in any::<bool>(),
    ) {
        let original = XtcPluginParams {
            distance_m,
            speaker_angle_deg,
            head_radius_m,
            fft_size: 512,
            beta_base,
            head_model,
            enabled,
            spectral_normalization,
            ..XtcPluginParams::default()
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: XtcPluginParams = serde_json::from_str(&json).unwrap();
        prop_assert!((original.distance_m - restored.distance_m).abs() < 1e-6);
        prop_assert!((original.speaker_angle_deg - restored.speaker_angle_deg).abs() < 1e-6);
        prop_assert!((original.head_radius_m - restored.head_radius_m).abs() < 1e-6);
        prop_assert!((original.beta_base - restored.beta_base).abs() < 1e-6);
        prop_assert_eq!(original.head_model, restored.head_model);
        prop_assert_eq!(original.enabled, restored.enabled);
        prop_assert_eq!(original.spectral_normalization, restored.spectral_normalization);
    }
}

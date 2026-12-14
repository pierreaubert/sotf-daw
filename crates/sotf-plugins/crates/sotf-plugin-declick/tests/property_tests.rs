// Property-based tests for sotf-plugin-declick.
//
// Invariants exercised:
//   - Finite output for randomized valid parameters (legacy fullband & multiband/periodic/width).
//   - Silence preservation: all-zero input produces all-zero output across all modes.
//   - reset() determinism: re-processing after reset reproduces initial output identically.
//   - Parameter round-trip and DeclickPluginParams / params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_declick::{DeclickPlugin, DeclickPluginParams, params::Params};

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn finite_output_randomized_params(
        channels in 1usize..=2usize,
        enabled in any::<bool>(),
        sensitivity in 1.0f32..=100.0f32,
        link_channels in any::<bool>(),
        mode in 0usize..=1usize,
        bands in 0usize..=2usize,
        crossover_hz in 80.0f32..=12_000.0f32,
        frequency_skew in -1.0f32..=1.0f32,
        repair_width in 0usize..=8usize,
        audition_residual in any::<bool>(),
        samples in prop::collection::vec(-1.0f32..=1.0f32, 256 * 2),
    ) {
        let params = DeclickPluginParams {
            enabled,
            sensitivity,
            link_channels,
            mode,
            bands,
            crossover_hz,
            frequency_skew,
            repair_width,
            audition_residual,
        };
        let mut plugin = DeclickPlugin::from_params(channels, 48_000.0, params).unwrap();
        let frames = 256;
        let mut buf = samples[..frames * channels].to_vec();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "DeclickPlugin produced non-finite output"
        );
    }

    #[test]
    fn silence_preservation(
        channels in 1usize..=2usize,
        sensitivity in 1.0f32..=100.0f32,
        mode in 0usize..=1usize,
        bands in 0usize..=2usize,
        repair_width in 0usize..=8usize,
        audition_residual in any::<bool>(),
    ) {
        let params = DeclickPluginParams {
            enabled: true,
            sensitivity,
            link_channels: true,
            mode,
            bands,
            crossover_hz: 4000.0,
            frequency_skew: 0.0,
            repair_width,
            audition_residual,
        };
        let mut plugin = DeclickPlugin::from_params(channels, 48_000.0, params).unwrap();
        let frames = 256;
        let mut buf = vec![0.0f32; frames * channels];
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|&s| s == 0.0),
            "silence input must produce exact zero output"
        );
    }

    #[test]
    fn reset_determinism(
        sensitivity in 1.0f32..=100.0f32,
        mode in 0usize..=1usize,
        bands in 0usize..=2usize,
        repair_width in 0usize..=4usize,
        input in prop::collection::vec(-1.0f32..=1.0f32, 256),
    ) {
        let params = DeclickPluginParams {
            enabled: true,
            sensitivity,
            link_channels: true,
            mode,
            bands,
            crossover_hz: 3000.0,
            frequency_skew: 0.0,
            repair_width,
            audition_residual: false,
        };
        let mut plugin = DeclickPlugin::from_params(1, 48_000.0, params).unwrap();
        let ctx = ProcessContext::new(48_000, 256);

        let mut out1 = input.clone();
        plugin.process_in_place(&mut out1, &ctx).unwrap();

        // Process a second block to dirty internal history, then reset.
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
        sensitivity in 1.0f32..=100.0f32,
        link_channels in any::<bool>(),
        frequency_skew in -1.0f32..=1.0f32,
        audition_residual in any::<bool>(),
    ) {
        let mut plugin = DeclickPlugin::new(2, 48_000.0).unwrap();

        plugin.parametric_set_parameter(ParameterId::from("enabled"), ParameterValue::Bool(enabled)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("sensitivity"), ParameterValue::Float(sensitivity)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("link_channels"), ParameterValue::Bool(link_channels)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("frequency_skew"), ParameterValue::Float(frequency_skew)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("audition_residual"), ParameterValue::Bool(audition_residual)).unwrap();

        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("enabled")), Some(ParameterValue::Bool(enabled)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("sensitivity")), Some(ParameterValue::Float(sensitivity)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("link_channels")), Some(ParameterValue::Bool(link_channels)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("frequency_skew")), Some(ParameterValue::Float(frequency_skew)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("audition_residual")), Some(ParameterValue::Bool(audition_residual)));
    }

    #[test]
    fn params_serde_round_trip(
        enabled in any::<bool>(),
        sensitivity in 1.0f64..=100.0f64,
        link_channels in any::<bool>(),
        mode in 0usize..=1usize,
        bands in 0usize..=2usize,
        crossover_hz in 80.0f64..=12_000.0f64,
        frequency_skew in -1.0f64..=1.0f64,
        repair_width in 0usize..=8usize,
        audition_residual in any::<bool>(),
    ) {
        let original = Params {
            enabled,
            sensitivity,
            link_channels,
            mode,
            bands,
            crossover_hz,
            frequency_skew,
            repair_width,
            audition_residual,
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(original.enabled, restored.enabled);
        prop_assert!((original.sensitivity - restored.sensitivity).abs() < 1e-12);
        prop_assert_eq!(original.link_channels, restored.link_channels);
        prop_assert_eq!(original.mode, restored.mode);
        prop_assert_eq!(original.bands, restored.bands);
        prop_assert!((original.crossover_hz - restored.crossover_hz).abs() < 1e-12);
        prop_assert!((original.frequency_skew - restored.frequency_skew).abs() < 1e-12);
        prop_assert_eq!(original.repair_width, restored.repair_width);
        prop_assert_eq!(original.audition_residual, restored.audition_residual);
    }
}

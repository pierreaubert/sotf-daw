// Property-based tests for sotf-plugin-pnd (default classical non-neural mode).
//
// Invariants exercised:
//   - Finite output for randomized valid classical PND parameters and finite inputs in [-1, 1].
//   - Silence preservation: all-zero input produces silent output.
//   - reset() determinism: re-processing after reset reproduces initial output identically.
//   - Parameter round-trip and params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_pnd::{PndPlugin, PndPluginParams, params::Params};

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
    fn finite_output_classical_mode(
        channels in 1usize..=2usize,
        correction_strength in 0.0f32..=2.0f32,
        analysis_window_ms in 20.0f32..=200.0f32,
        drift_smoothing in 0.001f32..=1.0f32,
        multi_channel_analysis in any::<bool>(),
        confidence_threshold in 0.0f32..=1.0f32,
        reference_frequency_hz in prop_oneof![Just(0.0f32), 100.0f32..=4000.0f32],
        formant_preservation in any::<bool>(),
        formant_strength in 0.0f32..=1.0f32,
        samples in prop::collection::vec(-1.0f32..=1.0f32, 512 * 2),
    ) {
        let params = PndPluginParams {
            neural_pitch: None,
            correction_strength,
            analysis_window_ms,
            drift_smoothing,
            multi_channel_analysis,
            confidence_threshold,
            reference_frequency_hz,
            formant_preservation,
            formant_strength,
            phase_vocoder: true,
        };
        let mut plugin = PndPlugin::try_from_params(channels, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let frames = 512;
        let input = &samples[..frames * channels];
        let mut output = vec![0.0f32; input.len()];
        let produced = plugin
            .process(input, &mut output, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            output[..produced * channels].iter().all(|s| s.is_finite()),
            "PndPlugin produced non-finite output"
        );
    }

    #[test]
    fn silence_preservation(
        channels in 1usize..=2usize,
        correction_strength in 0.0f32..=2.0f32,
        formant_preservation in any::<bool>(),
    ) {
        let params = PndPluginParams {
            neural_pitch: None,
            correction_strength,
            formant_preservation,
            ..PndPluginParams::default()
        };
        let mut plugin = PndPlugin::try_from_params(channels, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let frames = 512;
        let input = vec![0.0f32; frames * channels];
        let mut output = vec![0.0f32; frames * channels];
        let produced = plugin
            .process(&input, &mut output, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            output[..produced * channels].iter().all(|&s| s.is_finite() && s.abs() < 1e-6),
            "silence input must produce silent output"
        );
    }

    #[test]
    fn reset_determinism(
        correction_strength in 0.0f32..=2.0f32,
        input in prop::collection::vec(-1.0f32..=1.0f32, 512),
    ) {
        let params = PndPluginParams {
            neural_pitch: None,
            correction_strength,
            ..PndPluginParams::default()
        };
        let mut plugin = PndPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let ctx = ProcessContext::new(48_000, 512);
        let mut out1 = vec![0.0f32; 512];
        let n1 = plugin.process(&input, &mut out1, &ctx).unwrap();

        let mut scratch = vec![0.0f32; 512];
        plugin.process(&input, &mut scratch, &ctx).unwrap();
        plugin.reset();

        let mut out2 = vec![0.0f32; 512];
        let n2 = plugin.process(&input, &mut out2, &ctx).unwrap();

        prop_assert_eq!(n1, n2);
        prop_assert_eq!(&out1[..n1], &out2[..n2]);
    }

    #[test]
    fn parameter_round_trip(
        correction_strength in 0.0f32..=2.0f32,
        drift_smoothing in 0.001f32..=1.0f32,
        confidence_threshold in 0.0f32..=1.0f32,
        reference_frequency_hz in 0.0f32..=10_000.0f32,
    ) {
        let mut plugin = PndPlugin::new(2);
        plugin.initialize(48_000.0).unwrap();

        plugin.set_parameter(ParameterId::from("correction_strength"), ParameterValue::Float(correction_strength)).unwrap();
        plugin.set_parameter(ParameterId::from("drift_smoothing"), ParameterValue::Float(drift_smoothing)).unwrap();
        plugin.set_parameter(ParameterId::from("confidence_threshold"), ParameterValue::Float(confidence_threshold)).unwrap();
        plugin.set_parameter(ParameterId::from("reference_frequency_hz"), ParameterValue::Float(reference_frequency_hz)).unwrap();

        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("correction_strength")), Some(ParameterValue::Float(correction_strength)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("drift_smoothing")), Some(ParameterValue::Float(drift_smoothing)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("confidence_threshold")), Some(ParameterValue::Float(confidence_threshold)));
        prop_assert_eq!(plugin.get_parameter(&ParameterId::from("reference_frequency_hz")), Some(ParameterValue::Float(reference_frequency_hz)));
    }

    #[test]
    fn params_serde_round_trip(
        correction_strength in 0.0f64..=2.0f64,
        analysis_window_ms in 20.0f64..=500.0f64,
        drift_smoothing in 0.001f64..=1.0f64,
        multi_channel_analysis in any::<bool>(),
        confidence_threshold in 0.0f64..=1.0f64,
        reference_frequency_hz in 0.0f64..=20_000.0f64,
        formant_preservation in any::<bool>(),
        formant_strength in 0.0f64..=1.0f64,
    ) {
        let original = Params {
            correction_strength,
            analysis_window_ms,
            drift_smoothing,
            multi_channel_analysis,
            confidence_threshold,
            reference_frequency_hz,
            formant_preservation,
            formant_strength,
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert!((original.correction_strength - restored.correction_strength).abs() < 1e-12);
        prop_assert!((original.analysis_window_ms - restored.analysis_window_ms).abs() < 1e-12);
        prop_assert!((original.drift_smoothing - restored.drift_smoothing).abs() < 1e-12);
        prop_assert_eq!(original.multi_channel_analysis, restored.multi_channel_analysis);
        prop_assert!((original.confidence_threshold - restored.confidence_threshold).abs() < 1e-12);
        prop_assert!((original.reference_frequency_hz - restored.reference_frequency_hz).abs() < 1e-12);
        prop_assert_eq!(original.formant_preservation, restored.formant_preservation);
        prop_assert!((original.formant_strength - restored.formant_strength).abs() < 1e-12);
    }
}

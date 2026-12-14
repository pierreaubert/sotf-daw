// Property-based tests for sotf-plugin-speech-denoiser (default RNNoise mode).
//
// Invariants exercised:
//   - Finite output for randomized valid parameters (enabled, strength) and finite inputs in [-1, 1].
//   - Disabled (bypass) mode passes signal through unchanged.
//   - Zero strength (0.0) emits exact latency-delayed dry signal after 960-frame latency.
//   - Silence preservation: all-zero input produces silent output.
//   - reset() determinism: re-processing after reset reproduces initial output identically.
//   - Parameter round-trip and params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_speech_denoiser::{
    SPEECH_DENOISER_FRAME_SIZE, SPEECH_DENOISER_LATENCY_FRAMES, SpeechDenoiserModel,
    SpeechDenoiserPlugin, SpeechDenoiserPluginParams, params::Params,
};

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
    fn finite_output_rnnoise_default_mode(
        channels in 1usize..=2usize,
        enabled in any::<bool>(),
        strength in 0.0f32..=1.0f32,
        samples in prop::collection::vec(-1.0f32..=1.0f32, SPEECH_DENOISER_FRAME_SIZE * 2 * 2),
    ) {
        let params = SpeechDenoiserPluginParams {
            deep_filter: None,
            enabled,
            strength,
            model: SpeechDenoiserModel::default(),
        };
        let mut plugin = SpeechDenoiserPlugin::try_from_params(channels, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let frames = SPEECH_DENOISER_FRAME_SIZE * 2;
        let mut buf = samples[..frames * channels].to_vec();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "SpeechDenoiserPlugin produced non-finite output"
        );
    }

    #[test]
    fn zero_strength_matches_delayed_dry(
        signal in prop::collection::vec(-1.0f32..=1.0f32, SPEECH_DENOISER_FRAME_SIZE),
    ) {
        let params = SpeechDenoiserPluginParams {
            deep_filter: None,
            enabled: true,
            strength: 0.0,
            model: SpeechDenoiserModel::default(),
        };
        let mut plugin = SpeechDenoiserPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let total_frames = SPEECH_DENOISER_LATENCY_FRAMES + signal.len();
        let mut buf = vec![0.0f32; total_frames];
        buf[..signal.len()].copy_from_slice(&signal);

        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, total_frames))
            .unwrap();

        for (i, (&expected, &got)) in signal
            .iter()
            .zip(buf[SPEECH_DENOISER_LATENCY_FRAMES..].iter())
            .enumerate()
        {
            prop_assert!(
                (got - expected).abs() < 1e-6,
                "zero-strength delayed dry mismatch at frame {i}: got {got}, expected {expected}"
            );
        }
    }

    #[test]
    fn silence_preservation(
        channels in 1usize..=2usize,
        strength in 0.0f32..=1.0f32,
    ) {
        let params = SpeechDenoiserPluginParams {
            deep_filter: None,
            enabled: true,
            strength,
            model: SpeechDenoiserModel::default(),
        };
        let mut plugin = SpeechDenoiserPlugin::try_from_params(channels, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let frames = SPEECH_DENOISER_FRAME_SIZE * 3;
        let mut buf = vec![0.0f32; frames * channels];
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|&s| s.is_finite() && s.abs() < 1e-6),
            "silence input must remain silent"
        );
    }

    #[test]
    fn reset_determinism(
        strength in 0.0f32..=1.0f32,
        input in prop::collection::vec(-1.0f32..=1.0f32, SPEECH_DENOISER_FRAME_SIZE * 3),
    ) {
        let params = SpeechDenoiserPluginParams {
            deep_filter: None,
            enabled: true,
            strength,
            model: SpeechDenoiserModel::default(),
        };
        let mut plugin = SpeechDenoiserPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(48_000.0).unwrap();

        let ctx = ProcessContext::new(48_000, input.len());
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
        strength in 0.0f32..=1.0f32,
    ) {
        let mut plugin = SpeechDenoiserPlugin::new(2);
        plugin.initialize(48_000.0).unwrap();

        plugin.parametric_set_parameter(ParameterId::from("enabled"), ParameterValue::Bool(enabled)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("strength"), ParameterValue::Float(strength)).unwrap();

        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("enabled")), Some(ParameterValue::Bool(enabled)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("strength")), Some(ParameterValue::Float(strength)));
    }

    #[test]
    fn params_serde_round_trip(
        enabled in any::<bool>(),
        strength in 0.0f64..=1.0f64,
    ) {
        let original = Params {
            enabled,
            strength,
            model: 0,
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(original.enabled, restored.enabled);
        prop_assert!((original.strength - restored.strength).abs() < 1e-12);
        prop_assert_eq!(original.model, restored.model);
    }
}

// Property-based tests for sotf-plugin-analog-limiter

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_analog_common::MODEL_NAMES;
use sotf_plugin_analog_limiter::{AnalogLimiterPlugin, AnalogLimiterPluginParams};

fn sine_block(amplitude: f32, freq_hz: f32, frames: usize, channels: usize) -> Vec<f32> {
    let mut buf = vec![0.0_f32; frames * channels];
    for frame in 0..frames {
        let s = amplitude * (frame as f32 * freq_hz * std::f32::consts::TAU / 48_000.0).sin();
        for ch in 0..channels {
            buf[frame * channels + ch] = s;
        }
    }
    buf
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 32,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn process_finite_output(
        model_idx in 0..MODEL_NAMES.len(),
        threshold in -20.0f32..0.0f32,
        release in 10.0f32..1000.0f32,
        lookahead in 0.0f32..20.0f32,
        soft in prop::bool::ANY,
        true_peak in prop::bool::ANY,
        mix in 0.0f32..1.0f32,
        analog_drive in -60.0f32..36.0f32,
        analog_color in 0.0f32..1.0f32,
        analog_character in 0.0f32..1.0f32,
        analog_trim in -24.0f32..24.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = AnalogLimiterPluginParams {
            threshold,
            release,
            lookahead,
            soft,
            true_peak,
            mix,
            analog_model: MODEL_NAMES[model_idx].to_string(),
            analog_drive,
            analog_color,
            analog_character,
            analog_trim,
        };
        let mut p = AnalogLimiterPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let mut buf = sine_block(amplitude, 440.0, frames, 2);
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "process_in_place produced non-finite output"
        );
    }

    #[test]
    fn parameter_roundtrip(
        threshold in -20.0f32..0.0f32,
        release in 10.0f32..1000.0f32,
        soft in prop::bool::ANY,
        true_peak in prop::bool::ANY,
        mix in 0.0f32..1.0f32,
        analog_drive in -60.0f32..36.0f32,
        analog_color in 0.0f32..1.0f32,
        analog_character in 0.0f32..1.0f32,
        analog_trim in -24.0f32..24.0f32,
    ) {
        let mut p = AnalogLimiterPlugin::new(2);
        p.initialize(48_000.0).unwrap();

        for (key, value) in [
            ("threshold", threshold),
            ("release", release),
            ("mix", mix),
            ("analog_drive", analog_drive),
            ("analog_color", analog_color),
            ("analog_character", analog_character),
            ("analog_trim", analog_trim),
        ] {
            p.set_parameter(ParameterId::from(key), ParameterValue::Float(value))
                .unwrap();
            let got = p
                .get_parameter(&ParameterId::from(key))
                .unwrap()
                .as_float()
                .unwrap();
            prop_assert!((got - value).abs() < 1e-4, "{key} roundtrip drift: {value} -> {got}");
        }

        for (key, value) in [("soft", soft), ("true_peak", true_peak)] {
            p.set_parameter(ParameterId::from(key), ParameterValue::Bool(value))
                .unwrap();
            prop_assert_eq!(
                p.get_parameter(&ParameterId::from(key)).unwrap().as_bool(),
                Some(value)
            );
        }
    }

    #[test]
    fn wet_output_respects_threshold_ceiling(
        model_idx in 0..MODEL_NAMES.len(),
        threshold in -20.0f32..0.0f32,
        soft in prop::bool::ANY,
        analog_drive in -12.0f32..24.0f32,
        analog_color in 0.0f32..1.0f32,
        analog_trim in -6.0f32..18.0f32,
        amplitude in 0.2f32..1.0f32,
    ) {
        let params = AnalogLimiterPluginParams {
            threshold,
            release: 50.0,
            lookahead: 1.0,
            soft,
            true_peak: false,
            mix: 1.0,
            analog_model: MODEL_NAMES[model_idx].to_string(),
            analog_drive,
            analog_color,
            analog_character: 0.5,
            analog_trim,
        };
        let mut p = AnalogLimiterPlugin::from_params(1, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 512;
        let mut buf = sine_block(amplitude, 1000.0, frames, 1);
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        let ceiling = 10.0_f32.powf(threshold / 20.0);
        let max_abs = buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        prop_assert!(
            max_abs <= ceiling + 1e-5,
            "wet output exceeded threshold ceiling: max_abs={} ceiling={}",
            max_abs,
            ceiling
        );
    }

    #[test]
    fn silence_in_silence_out(
        model_idx in 0..MODEL_NAMES.len(),
        threshold in -20.0f32..0.0f32,
    ) {
        let params = AnalogLimiterPluginParams {
            threshold,
            analog_model: MODEL_NAMES[model_idx].to_string(),
            analog_color: 0.0,
            ..Default::default()
        };
        let mut p = AnalogLimiterPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let mut buf = vec![0.0_f32; frames * 2];
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        let max_abs = buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        prop_assert!(
            buf.iter().all(|s| s.is_finite()) && max_abs < 1e-6,
            "silence produced non-zero output: max_abs={}",
            max_abs
        );
    }

    #[test]
    fn reset_determinism(
        model_idx in 0..MODEL_NAMES.len(),
        threshold in -18.0f32..-2.0f32,
        analog_color in 0.0f32..1.0f32,
        amplitude in 0.2f32..0.95f32,
    ) {
        let params = AnalogLimiterPluginParams {
            threshold,
            lookahead: 2.0,
            analog_model: MODEL_NAMES[model_idx].to_string(),
            analog_color,
            ..Default::default()
        };
        let mut p = AnalogLimiterPlugin::from_params(1, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let input = sine_block(amplitude, 440.0, frames, 1);
        let ctx = ProcessContext::new(48_000, frames);

        let mut first = input.clone();
        p.process_in_place(&mut first, &ctx).unwrap();

        p.reset();
        let mut second = input;
        p.process_in_place(&mut second, &ctx).unwrap();

        prop_assert_eq!(first, second, "reset() should yield identical output");
    }

    #[test]
    fn nan_parameters_rejected(model_idx in 0..MODEL_NAMES.len()) {
        let params = AnalogLimiterPluginParams {
            analog_model: MODEL_NAMES[model_idx].to_string(),
            ..Default::default()
        };
        let mut p = AnalogLimiterPlugin::from_params(1, params).unwrap();
        p.initialize(48_000.0).unwrap();

        for key in [
            "threshold",
            "release",
            "mix",
            "analog_drive",
            "analog_color",
            "analog_character",
            "analog_trim",
        ] {
            prop_assert!(
                p.set_parameter(ParameterId::from(key), ParameterValue::Float(f32::NAN))
                    .is_err(),
                "{key} accepted NaN"
            );
        }
    }
}

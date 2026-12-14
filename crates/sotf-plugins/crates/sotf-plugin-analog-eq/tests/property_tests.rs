// Property-based tests for sotf-plugin-analog-eq

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_analog_common::MODEL_NAMES;
use sotf_plugin_analog_eq::{AnalogEqPlugin, AnalogEqPluginParams};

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
        low_freq in 20.0f64..500.0f64,
        low_gain in -24.0f64..24.0f64,
        mid1_freq in 100.0f64..5000.0f64,
        mid1_gain in -24.0f64..24.0f64,
        mid1_q in 0.1f64..10.0f64,
        mid2_freq in 500.0f64..12000.0f64,
        mid2_gain in -24.0f64..24.0f64,
        mid2_q in 0.1f64..10.0f64,
        high_freq in 2000.0f64..20000.0f64,
        high_gain in -24.0f64..24.0f64,
        analog_drive in -60.0f64..36.0f64,
        analog_color in 0.0f64..1.0f64,
        analog_character in 0.0f64..1.0f64,
        analog_trim in -24.0f64..24.0f64,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = AnalogEqPluginParams {
            low_freq,
            low_gain,
            mid1_freq,
            mid1_gain,
            mid1_q,
            mid2_freq,
            mid2_gain,
            mid2_q,
            high_freq,
            high_gain,
            analog_model: MODEL_NAMES[model_idx].to_string(),
            analog_drive,
            analog_color,
            analog_character,
            analog_trim,
        };
        let mut p = AnalogEqPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let mut buf = sine_block(amplitude, 1000.0, frames, 2);
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "process_in_place produced non-finite output"
        );
    }

    #[test]
    fn parameter_roundtrip(
        low_freq in 20.0f32..500.0f32,
        low_gain in -24.0f32..24.0f32,
        mid1_freq in 100.0f32..5000.0f32,
        mid1_gain in -24.0f32..24.0f32,
        mid1_q in 0.1f32..10.0f32,
        mid2_freq in 500.0f32..12000.0f32,
        mid2_gain in -24.0f32..24.0f32,
        mid2_q in 0.1f32..10.0f32,
        high_freq in 2000.0f32..20000.0f32,
        high_gain in -24.0f32..24.0f32,
        analog_drive in -60.0f32..36.0f32,
        analog_color in 0.0f32..1.0f32,
        analog_character in 0.0f32..1.0f32,
        analog_trim in -24.0f32..24.0f32,
    ) {
        let mut p = AnalogEqPlugin::new(2);
        p.initialize(48_000.0).unwrap();

        for (key, value) in [
            ("low_freq", low_freq),
            ("low_gain", low_gain),
            ("mid1_freq", mid1_freq),
            ("mid1_gain", mid1_gain),
            ("mid1_q", mid1_q),
            ("mid2_freq", mid2_freq),
            ("mid2_gain", mid2_gain),
            ("mid2_q", mid2_q),
            ("high_freq", high_freq),
            ("high_gain", high_gain),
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
            prop_assert!((got - value).abs() < 1e-3, "{key} roundtrip drift: {value} -> {got}");
        }
    }

    #[test]
    fn flat_eq_zero_color_passthrough(
        low_freq in 20.0f64..500.0f64,
        mid1_freq in 100.0f64..5000.0f64,
        mid2_freq in 500.0f64..12000.0f64,
        high_freq in 2000.0f64..20000.0f64,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = AnalogEqPluginParams {
            low_freq,
            low_gain: 0.0,
            mid1_freq,
            mid1_gain: 0.0,
            mid2_freq,
            mid2_gain: 0.0,
            high_freq,
            high_gain: 0.0,
            analog_color: 0.0,
            ..Default::default()
        };
        let mut p = AnalogEqPlugin::from_params(1, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let input = sine_block(amplitude, 1000.0, frames, 1);
        let mut output = input.clone();
        p.process_in_place(&mut output, &ProcessContext::new(48_000, frames))
            .unwrap();

        let max_err = input
            .iter()
            .zip(&output)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        prop_assert!(
            max_err < 1e-4,
            "flat EQ with color=0 should pass input through: max_err={}",
            max_err
        );
    }

    #[test]
    fn silence_in_silence_out(
        model_idx in 0..MODEL_NAMES.len(),
        low_gain in -18.0f64..18.0f64,
        high_gain in -18.0f64..18.0f64,
    ) {
        let params = AnalogEqPluginParams {
            low_gain,
            high_gain,
            analog_model: MODEL_NAMES[model_idx].to_string(),
            analog_color: 0.0,
            ..Default::default()
        };
        let mut p = AnalogEqPlugin::from_params(2, params).unwrap();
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
        low_gain in -12.0f64..12.0f64,
        mid1_gain in -12.0f64..12.0f64,
        analog_color in 0.0f64..1.0f64,
        amplitude in 0.05f32..0.9f32,
    ) {
        let params = AnalogEqPluginParams {
            low_gain,
            mid1_gain,
            analog_model: MODEL_NAMES[model_idx].to_string(),
            analog_color,
            ..Default::default()
        };
        let mut p = AnalogEqPlugin::from_params(1, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let input = sine_block(amplitude, 600.0, frames, 1);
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
        let params = AnalogEqPluginParams {
            analog_model: MODEL_NAMES[model_idx].to_string(),
            ..Default::default()
        };
        let mut p = AnalogEqPlugin::from_params(1, params).unwrap();
        p.initialize(48_000.0).unwrap();

        for key in [
            "low_freq",
            "low_gain",
            "mid1_freq",
            "mid1_gain",
            "mid1_q",
            "mid2_freq",
            "mid2_gain",
            "mid2_q",
            "high_freq",
            "high_gain",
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

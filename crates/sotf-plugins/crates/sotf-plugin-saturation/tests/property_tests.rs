// Property-based tests for sotf-plugin-saturation

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_saturation::params::{MODES, OVERSAMPLING_OPTIONS};
use sotf_plugin_saturation::{SaturationPlugin, SaturationPluginParams};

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
        mode_idx in 0..MODES.len(),
        os_idx in 0..OVERSAMPLING_OPTIONS.len(),
        drive in 1.0f32..20.0f32,
        tone in 1.0f32..3.0f32,
        exciter_freq in 500.0f32..10000.0f32,
        output_gain_db in -12.0f32..12.0f32,
        mix in 0.0f32..1.0f32,
        dynamic_amount in 0.0f32..1.0f32,
        dynamic_attack_ms in 0.1f32..100.0f32,
        dynamic_release_ms in 1.0f32..500.0f32,
        dc_blocker_enabled in prop::bool::ANY,
        use_adaa in prop::bool::ANY,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = SaturationPluginParams {
            mode: MODES[mode_idx].to_string(),
            drive,
            tone,
            exciter_freq,
            oversampling: OVERSAMPLING_OPTIONS[os_idx].to_string(),
            output_gain_db,
            mix,
            dynamic_amount,
            dynamic_attack_ms,
            dynamic_release_ms,
            dc_blocker_enabled,
            use_adaa,
        };
        let mut p = SaturationPlugin::from_params(2, params).unwrap();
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
        drive in 1.0f32..20.0f32,
        tone in 1.0f32..3.0f32,
        output_gain in -12.0f32..12.0f32,
        mix in 0.0f32..1.0f32,
        dynamic_amount in 0.0f32..1.0f32,
        dynamic_attack_ms in 0.1f32..100.0f32,
        dynamic_release_ms in 1.0f32..500.0f32,
    ) {
        let mut p = SaturationPlugin::new(2);
        p.initialize(48_000.0).unwrap();

        for (key, value) in [
            ("drive", drive),
            ("tone", tone),
            ("output_gain", output_gain),
            ("mix", mix),
            ("dynamic_amount", dynamic_amount),
            ("dynamic_attack_ms", dynamic_attack_ms),
            ("dynamic_release_ms", dynamic_release_ms),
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
    }

    #[test]
    fn silence_in_silence_out(
        mode_idx in 0..MODES.len(),
        os_idx in 0..OVERSAMPLING_OPTIONS.len(),
        drive in 1.0f32..20.0f32,
        tone in 1.0f32..3.0f32,
        dc_blocker_enabled in prop::bool::ANY,
        use_adaa in prop::bool::ANY,
    ) {
        let params = SaturationPluginParams {
            mode: MODES[mode_idx].to_string(),
            drive,
            tone,
            oversampling: OVERSAMPLING_OPTIONS[os_idx].to_string(),
            dc_blocker_enabled,
            use_adaa,
            mix: 1.0,
            ..Default::default()
        };
        let mut p = SaturationPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let mut buf = vec![0.0_f32; frames * 2];
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        let max_abs = buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        prop_assert!(
            buf.iter().all(|s| s.is_finite()) && max_abs < 1e-5,
            "silence produced non-zero output in mode {}: max_abs={}",
            MODES[mode_idx],
            max_abs
        );
    }

    #[test]
    fn dry_mix_passthrough(
        mode_idx in prop::sample::select(vec![0usize, 1, 2, 4]),
        drive in 1.0f32..20.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = SaturationPluginParams {
            mode: MODES[mode_idx].to_string(),
            drive,
            oversampling: "Off".to_string(),
            output_gain_db: 0.0,
            mix: 0.0,
            ..Default::default()
        };
        let mut p = SaturationPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let input = sine_block(amplitude, 440.0, frames, 2);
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
            "mix=0 in mode {} should pass signal through unchanged: max_err={}",
            MODES[mode_idx],
            max_err
        );
    }

    #[test]
    fn dry_mix_exciter_is_allpass_unity_rms(
        drive in 1.0f32..20.0f32,
        exciter_freq in 500.0f32..10000.0f32,
        amplitude in 0.1f32..0.9f32,
    ) {
        // Exciter mode phase-aligns its dry reference to the LR4 crossover sum
        // (unity-magnitude all-pass) so dry/wet never nulls at exciter_freq.
        let params = SaturationPluginParams {
            mode: "Exciter".to_string(),
            drive,
            exciter_freq,
            oversampling: "Off".to_string(),
            output_gain_db: 0.0,
            mix: 0.0,
            ..Default::default()
        };
        let mut p = SaturationPlugin::from_params(1, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 2048;
        let input = sine_block(amplitude, 1000.0, frames, 1);
        let mut output = input.clone();
        p.process_in_place(&mut output, &ProcessContext::new(48_000, frames))
            .unwrap();

        // Measure steady-state second half after LR4 filter settling
        let half = frames / 2;
        let rms_in = (input[half..].iter().map(|x| x * x).sum::<f32>() / half as f32).sqrt();
        let rms_out = (output[half..].iter().map(|x| x * x).sum::<f32>() / half as f32).sqrt();
        let rel_err = (rms_out - rms_in).abs() / (rms_in + 1e-12);
        prop_assert!(
            rel_err < 0.02,
            "Exciter mix=0 should have unity steady-state magnitude: rms_in={} rms_out={}",
            rms_in,
            rms_out
        );
    }

    #[test]
    fn reset_determinism(
        mode_idx in 0..MODES.len(),
        os_idx in 0..OVERSAMPLING_OPTIONS.len(),
        drive in 1.0f32..12.0f32,
        amplitude in 0.1f32..0.9f32,
    ) {
        let params = SaturationPluginParams {
            mode: MODES[mode_idx].to_string(),
            drive,
            oversampling: OVERSAMPLING_OPTIONS[os_idx].to_string(),
            mix: 1.0,
            ..Default::default()
        };
        let mut p = SaturationPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let input = sine_block(amplitude, 440.0, frames, 2);
        let ctx = ProcessContext::new(48_000, frames);

        let mut first = input.clone();
        p.process_in_place(&mut first, &ctx).unwrap();

        p.reset();
        let mut second = input;
        p.process_in_place(&mut second, &ctx).unwrap();

        prop_assert_eq!(first, second, "reset() should yield identical output");
    }

    #[test]
    fn nan_parameters_rejected(mode_idx in 0..MODES.len()) {
        let params = SaturationPluginParams {
            mode: MODES[mode_idx].to_string(),
            ..Default::default()
        };
        let mut p = SaturationPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        for key in [
            "drive",
            "tone",
            "output_gain",
            "mix",
            "dynamic_amount",
            "dynamic_attack_ms",
            "dynamic_release_ms",
        ] {
            prop_assert!(
                p.set_parameter(ParameterId::from(key), ParameterValue::Float(f32::NAN))
                    .is_err(),
                "{key} accepted NaN"
            );
        }
    }
}

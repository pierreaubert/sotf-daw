// Property-based tests for sotf-plugin-de-esser

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_de_esser::params::{MODES, SPLIT_TOPOLOGIES};
use sotf_plugin_de_esser::{DeEsserPlugin, DeEsserPluginParams};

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
        frequency in 2000.0f32..16000.0f32,
        q in 0.5f32..5.0f32,
        threshold in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        attack_ms in 0.1f32..10.0f32,
        release_ms in 5.0f32..200.0f32,
        mode_idx in 0..MODES.len(),
        topo_idx in 0..SPLIT_TOPOLOGIES.len(),
        mix in 0.0f32..1.0f32,
        range_db in 0.0f32..60.0f32,
        stereo_link in 0.0f32..1.0f32,
        lookahead_ms in 0.0f32..20.0f32,
        ms_mode in prop::bool::ANY,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = DeEsserPluginParams {
            frequency,
            q,
            threshold,
            ratio,
            attack_ms,
            release_ms,
            mode: MODES[mode_idx].to_string(),
            mix,
            range_db,
            stereo_link,
            lookahead_ms,
            split_topology: SPLIT_TOPOLOGIES[topo_idx].to_string(),
            ms_mode,
            sidechain_external: false,
        };
        let mut p = DeEsserPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        let frames = 256;
        let mut buf = sine_block(amplitude, 7000.0, frames, 2);
        p.process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "process_in_place produced non-finite output"
        );
    }

    #[test]
    fn parameter_roundtrip(
        threshold in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        attack in 0.1f32..10.0f32,
        release in 5.0f32..200.0f32,
        mix in 0.0f32..1.0f32,
        range_db in 0.0f32..60.0f32,
        stereo_link in 0.0f32..1.0f32,
        ms_mode in prop::bool::ANY,
    ) {
        let mut p = DeEsserPlugin::new(2);
        p.initialize(48_000.0).unwrap();

        for (key, value) in [
            ("threshold", threshold),
            ("ratio", ratio),
            ("attack", attack),
            ("release", release),
            ("mix", mix),
            ("range_db", range_db),
            ("stereo_link", stereo_link),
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

        p.set_parameter(ParameterId::from("ms_mode"), ParameterValue::Bool(ms_mode))
            .unwrap();
        prop_assert_eq!(
            p.get_parameter(&ParameterId::from("ms_mode"))
                .unwrap()
                .as_bool(),
            Some(ms_mode)
        );
    }

    #[test]
    fn silence_in_silence_out(
        mode_idx in 0..MODES.len(),
        topo_idx in 0..SPLIT_TOPOLOGIES.len(),
        threshold in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
    ) {
        let params = DeEsserPluginParams {
            threshold,
            ratio,
            mode: MODES[mode_idx].to_string(),
            split_topology: SPLIT_TOPOLOGIES[topo_idx].to_string(),
            ..Default::default()
        };
        let mut p = DeEsserPlugin::from_params(2, params).unwrap();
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
    fn dry_mix_passthrough(
        threshold in -60.0f32..0.0f32,
        ratio in 1.0f32..20.0f32,
        amplitude in -1.0f32..1.0f32,
    ) {
        let params = DeEsserPluginParams {
            threshold,
            ratio,
            mode: MODES[0].to_string(), // Wideband (zero split latency)
            lookahead_ms: 0.0,
            mix: 0.0,
            ..Default::default()
        };
        let mut p = DeEsserPlugin::from_params(1, params).unwrap();
        p.initialize(48_000.0).unwrap();
        p.reset();

        // Warm up mix smoother to ensure full convergence to 0.0
        let mut warmup = vec![0.0_f32; 2048];
        let warmup_len = warmup.len();
        p.process_in_place(&mut warmup, &ProcessContext::new(48_000, warmup_len))
            .unwrap();

        let frames = 256;
        let input = sine_block(amplitude, 7000.0, frames, 1);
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
            "mix=0 should pass signal through unchanged: max_err={}",
            max_err
        );
    }

    #[test]
    fn reset_determinism(
        mode_idx in 0..MODES.len(),
        topo_idx in 0..SPLIT_TOPOLOGIES.len(),
        threshold in -40.0f32..-6.0f32,
        lookahead_ms in 0.0f32..10.0f32,
        amplitude in 0.1f32..0.9f32,
    ) {
        let params = DeEsserPluginParams {
            threshold,
            mode: MODES[mode_idx].to_string(),
            split_topology: SPLIT_TOPOLOGIES[topo_idx].to_string(),
            lookahead_ms,
            ..Default::default()
        };
        let mut p = DeEsserPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();
        p.reset();

        let frames = 256;
        let input = sine_block(amplitude, 7000.0, frames, 2);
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
        let params = DeEsserPluginParams {
            mode: MODES[mode_idx].to_string(),
            ..Default::default()
        };
        let mut p = DeEsserPlugin::from_params(2, params).unwrap();
        p.initialize(48_000.0).unwrap();

        for key in [
            "threshold",
            "ratio",
            "attack",
            "release",
            "mix",
            "range_db",
            "stereo_link",
        ] {
            prop_assert!(
                p.set_parameter(ParameterId::from(key), ParameterValue::Float(f32::NAN))
                    .is_err(),
                "{key} accepted NaN"
            );
        }
    }
}

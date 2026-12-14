// Property-based tests for sotf-plugin-beamformer.
//
// Invariants exercised:
//   - Finite mono output across randomized microphone counts (2..=8), spacings, steer angles, and all 3 algorithms (MVDR, Superdirective, GSC).
//   - reset() determinism: processing the same multi-hop block after reset() yields identical output.
//   - Silence-in produces exact zero output across all algorithms.
//   - Structural parameter readback matches constructed BeamformerPluginParams.
//   - Broadside coherent signal (steer_angle = 0, identical across mics) produces finite, non-zero output.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_beamformer::{BeamformerPlugin, BeamformerPluginParams};

const SR: f64 = 48_000.0;
// 2 x FFT_SIZE (512) = 1024 frames so WOLA synthesis and adaptive updates execute over multiple hops.
const FRAMES: usize = 1024;

fn params_strategy() -> impl Strategy<Value = BeamformerPluginParams> {
    (
        2usize..=8usize,
        1.0f32..=50.0f32,
        -180.0f32..=180.0f32,
        0usize..=2usize,
    )
        .prop_map(
            |(num_mics, mic_spacing_cm, steer_angle_deg, beamformer_type)| BeamformerPluginParams {
                num_mics,
                mic_spacing_cm,
                steer_angle_deg,
                beamformer_type,
            },
        )
}

fn deterministic_mic_array(frames: usize, num_mics: usize, seed: u64, scale: f32) -> Vec<f32> {
    let mut state = seed.wrapping_add(0xBF58_476D_1CE4_E5B9);
    let mut buf = Vec::with_capacity(frames * num_mics);
    for _ in 0..(frames * num_mics) {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let unit = ((state >> 40) as f32) / ((1u32 << 24) as f32) * 2.0 - 1.0;
        buf.push(unit * scale);
    }
    buf
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 24,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn finite_output_across_algorithms_and_geometries(
        params in params_strategy(),
        seed in any::<u64>(),
        scale in 0.0f32..=1.0f32,
    ) {
        let num_mics = params.num_mics;
        let mut plugin = BeamformerPlugin::from_params(SR, params).unwrap();
        plugin.initialize(SR).unwrap();
        prop_assert_eq!(plugin.input_channels(), num_mics);
        prop_assert_eq!(plugin.output_channels(), 1);

        let input = deterministic_mic_array(FRAMES, num_mics, seed, scale);
        let mut output = vec![0.0f32; FRAMES];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "beamformer produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        params in params_strategy(),
        seed in any::<u64>(),
    ) {
        let num_mics = params.num_mics;
        let mut plugin = BeamformerPlugin::from_params(SR, params).unwrap();
        plugin.initialize(SR).unwrap();

        let input = deterministic_mic_array(FRAMES, num_mics, seed, 0.7);
        let ctx = ProcessContext::new(SR, FRAMES);

        let mut out1 = vec![0.0f32; FRAMES];
        plugin.process(&input, &mut out1, &ctx).unwrap();

        let mut extra = vec![0.0f32; FRAMES];
        plugin.process(&input, &mut extra, &ctx).unwrap();

        plugin.reset();
        let mut out2 = vec![0.0f32; FRAMES];
        plugin.process(&input, &mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2, "output after reset() differed from fresh state");
    }

    #[test]
    fn silence_in_produces_zero_out(params in params_strategy()) {
        let num_mics = params.num_mics;
        let mut plugin = BeamformerPlugin::from_params(SR, params).unwrap();
        plugin.initialize(SR).unwrap();

        let input = vec![0.0f32; FRAMES * num_mics];
        let mut output = vec![1.0f32; FRAMES];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            output.iter().all(|&s| s == 0.0),
            "silence input produced non-zero output: max={}",
            output.iter().copied().map(f32::abs).fold(0.0f32, f32::max)
        );
    }

    #[test]
    fn broadside_coherent_tone_passes_with_energy(
        num_mics in 2usize..=6usize,
        mic_spacing_cm in 2.0f32..=20.0f32,
        beamformer_type in 0usize..=2usize,
        freq_hz in 300.0f32..=2000.0f32,
    ) {
        let params = BeamformerPluginParams {
            num_mics,
            mic_spacing_cm,
            steer_angle_deg: 0.0,
            beamformer_type,
        };
        let mut plugin = BeamformerPlugin::from_params(SR, params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut input = vec![0.0f32; FRAMES * num_mics];
        for frame in 0..FRAMES {
            let sample = (std::f32::consts::TAU * freq_hz * (frame as f32) / (SR as f32)).sin() * 0.5;
            for mic in 0..num_mics {
                input[frame * num_mics + mic] = sample;
            }
        }
        let mut output = vec![0.0f32; FRAMES];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(output.iter().all(|s| s.is_finite()));
        let peak = output.iter().copied().map(f32::abs).fold(0.0f32, f32::max);
        prop_assert!(
            peak > 0.05,
            "broadside coherent tone should survive beamforming: peak={peak}"
        );
    }

    #[test]
    fn parameter_readback_matches_config(params in params_strategy()) {
        let plugin = BeamformerPlugin::from_params(SR, params.clone()).unwrap();

        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("num_mics")),
            Some(ParameterValue::Int(params.num_mics as i32))
        );
        match plugin.get_parameter(&ParameterId::from("mic_spacing_cm")) {
            Some(ParameterValue::Float(got)) => prop_assert!((got - params.mic_spacing_cm).abs() < 1e-4),
            other => prop_assert!(false, "expected Float for mic_spacing_cm, got {other:?}"),
        }
        match plugin.get_parameter(&ParameterId::from("steer_angle_deg")) {
            Some(ParameterValue::Float(got)) => prop_assert!((got - params.steer_angle_deg).abs() < 1e-4),
            other => prop_assert!(false, "expected Float for steer_angle_deg, got {other:?}"),
        }
        let expected_type = match params.beamformer_type {
            0 => "MVDR",
            1 => "Superdirective",
            _ => "GSC",
        };
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("beamformer_type")),
            Some(ParameterValue::String(expected_type.to_owned()))
        );
    }
}

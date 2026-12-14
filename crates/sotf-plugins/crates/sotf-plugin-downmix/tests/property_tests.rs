// Property-based tests for sotf-plugin-downmix.
//
// Invariants exercised:
//   - Finite stereo output across randomized layouts, spectral/time-domain modes, gains, and inputs in [-1, 1].
//   - reset() determinism: processing the same block after reset() yields identical output.
//   - Silence-in produces zero stereo output in both time-domain and spectral paths.
//   - Parameter set/get round-trip for runtime parameters and readback for structural parameters.
//   - 2-channel time-domain downmix passes stereo input through unchanged.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_downmix::{DownmixPlugin, DownmixPluginParams};

const SR: f64 = 48_000.0;
// Exceeds FFT_SIZE (2048) so WOLA spectral paths (phase_coherence / matrix_ltrt) actually execute.
const SPECTRAL_FRAMES: usize = 2560;
const TIME_FRAMES: usize = 128;

fn layout_strategy() -> impl Strategy<Value = (usize, Option<&'static str>)> {
    prop_oneof![
        Just((6, None)),          // 5.1
        Just((8, Some("7.1"))),   // 7.1
        Just((8, Some("5.1.2"))), // 5.1.2
        Just((10, Some("5.1.4"))),
    ]
}

fn params_strategy() -> impl Strategy<Value = DownmixPluginParams> {
    (
        layout_strategy(),
        -12.0f32..=0.0f32,
        -12.0f32..=0.0f32,
        -60.0f32..=0.0f32,
        -60.0f32..=0.0f32,
        any::<bool>(),
        100.0f32..=1000.0f32,
        1000.0f32..=5000.0f32,
        any::<bool>(),
        any::<bool>(),
    )
        .prop_map(
            |(
                (input_channels, input_layout),
                center_gain_db,
                surround_gain_db,
                height_gain_db,
                lfe_gain_db,
                phase_coherence,
                phase_blend_low_hz,
                phase_blend_high_hz,
                itu_mode,
                matrix_ltrt,
            )| DownmixPluginParams {
                input_channels,
                input_layout: input_layout.map(str::to_owned),
                center_gain_db,
                surround_gain_db,
                height_gain_db,
                lfe_gain_db,
                phase_coherence,
                phase_blend_low_hz,
                phase_blend_high_hz,
                itu_mode,
                matrix_ltrt,
            },
        )
}

fn deterministic_multichannel_input(frames: usize, channels: usize, seed: u64, scale: f32) -> Vec<f32> {
    let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut buf = Vec::with_capacity(frames * channels);
    for _ in 0..(frames * channels) {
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
    fn finite_output_across_layouts_and_modes(
        params in params_strategy(),
        seed in any::<u64>(),
        scale in 0.0f32..=1.0f32,
    ) {
        let in_ch = params.input_channels;
        let frames = if params.phase_coherence || params.matrix_ltrt {
            SPECTRAL_FRAMES
        } else {
            TIME_FRAMES
        };
        let mut plugin = DownmixPlugin::try_from_params(params).unwrap();
        plugin.initialize(SR).unwrap();

        let input = deterministic_multichannel_input(frames, in_ch, seed, scale);
        let mut output = vec![0.0f32; frames * 2];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, frames))
            .unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "downmix produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        params in params_strategy(),
        seed in any::<u64>(),
    ) {
        let in_ch = params.input_channels;
        let frames = if params.phase_coherence || params.matrix_ltrt {
            SPECTRAL_FRAMES
        } else {
            TIME_FRAMES
        };
        let mut plugin = DownmixPlugin::try_from_params(params).unwrap();
        plugin.initialize(SR).unwrap();

        let input = deterministic_multichannel_input(frames, in_ch, seed, 0.8);
        let ctx = ProcessContext::new(SR, frames);

        let mut out1 = vec![0.0f32; frames * 2];
        plugin.process(&input, &mut out1, &ctx).unwrap();

        let mut extra = vec![0.0f32; frames * 2];
        plugin.process(&input, &mut extra, &ctx).unwrap();

        plugin.reset();
        let mut out2 = vec![0.0f32; frames * 2];
        plugin.process(&input, &mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2, "output after reset() differed from fresh state");
    }

    #[test]
    fn silence_in_produces_zero_out(params in params_strategy()) {
        let in_ch = params.input_channels;
        let frames = if params.phase_coherence || params.matrix_ltrt {
            SPECTRAL_FRAMES
        } else {
            TIME_FRAMES
        };
        let mut plugin = DownmixPlugin::try_from_params(params).unwrap();
        plugin.initialize(SR).unwrap();

        let input = vec![0.0f32; frames * in_ch];
        let mut output = vec![1.0f32; frames * 2];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, frames))
            .unwrap();

        prop_assert!(
            output.iter().all(|&s| s == 0.0),
            "silence input produced non-zero output: max={}",
            output.iter().copied().map(f32::abs).fold(0.0f32, f32::max)
        );
    }

    #[test]
    fn stereo_time_domain_passthrough(
        input in prop::collection::vec(-1.0f32..=1.0f32, (TIME_FRAMES * 2)..=(TIME_FRAMES * 2)),
    ) {
        let params = DownmixPluginParams {
            input_channels: 2,
            input_layout: None,
            center_gain_db: -3.0,
            surround_gain_db: -3.0,
            height_gain_db: -6.0,
            lfe_gain_db: -10.0,
            phase_coherence: false,
            phase_blend_low_hz: 500.0,
            phase_blend_high_hz: 2000.0,
            itu_mode: false,
            matrix_ltrt: false,
        };
        let mut plugin = DownmixPlugin::try_from_params(params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut output = vec![0.0f32; TIME_FRAMES * 2];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, TIME_FRAMES))
            .unwrap();

        for (i, (&got, &expected)) in output.iter().zip(input.iter()).enumerate() {
            prop_assert!(
                (got - expected).abs() < 1e-5,
                "stereo passthrough mismatch at sample {i}: got {got}, expected {expected}"
            );
        }
    }

    #[test]
    fn parameter_roundtrip(
        center_gain_db in -12.0f32..=0.0f32,
        surround_gain_db in -12.0f32..=0.0f32,
        height_gain_db in -60.0f32..=0.0f32,
        lfe_gain_db in -60.0f32..=0.0f32,
        phase_blend_low_hz in 100.0f32..=1000.0f32,
        phase_blend_high_hz in 1000.0f32..=5000.0f32,
        itu_mode in any::<bool>(),
        phase_coherence in any::<bool>(),
        matrix_ltrt in any::<bool>(),
    ) {
        let init_params = DownmixPluginParams {
            input_channels: 6,
            input_layout: None,
            center_gain_db: -3.0,
            surround_gain_db: -3.0,
            height_gain_db: -6.0,
            lfe_gain_db: -10.0,
            phase_coherence,
            phase_blend_low_hz: 500.0,
            phase_blend_high_hz: 2000.0,
            itu_mode: false,
            matrix_ltrt,
        };
        let mut plugin = DownmixPlugin::try_from_params(init_params).unwrap();
        plugin.initialize(SR).unwrap();

        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("phase_coherence")),
            Some(ParameterValue::Bool(phase_coherence))
        );
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("matrix_ltrt")),
            Some(ParameterValue::Bool(matrix_ltrt))
        );

        let float_cases = [
            ("center_gain_db", center_gain_db),
            ("surround_gain_db", surround_gain_db),
            ("height_gain_db", height_gain_db),
            ("lfe_gain_db", lfe_gain_db),
            ("phase_blend_low_hz", phase_blend_low_hz),
            ("phase_blend_high_hz", phase_blend_high_hz),
        ];
        for (key, val) in float_cases {
            plugin
                .set_parameter(ParameterId::from(key), ParameterValue::Float(val))
                .unwrap();
            match plugin.get_parameter(&ParameterId::from(key)) {
                Some(ParameterValue::Float(got)) => {
                    prop_assert!(
                        (got - val).abs() < 1e-4,
                        "parameter {key} roundtrip mismatch: set {val}, got {got}"
                    );
                }
                other => prop_assert!(false, "expected Float for {key}, got {other:?}"),
            }
        }

        plugin
            .set_parameter(ParameterId::from("itu_mode"), ParameterValue::Bool(itu_mode))
            .unwrap();
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("itu_mode")),
            Some(ParameterValue::Bool(itu_mode))
        );
    }
}

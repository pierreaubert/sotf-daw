// Property-based tests for sotf-plugin-mono-to-stereo.
//
// Invariants exercised:
//   - Finite stereo output for randomized valid parameters and finite mono inputs in [-1, 1].
//   - Parameter set/get round-trip for every exposed parameter.
//   - reset() determinism: processing the same block after reset() yields identical output.
//   - Silence-in produces zero stereo output.
//   - Zero width and zero Haas delay duplicates mono input identically to L and R.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_mono_to_stereo::{MonoToStereoPlugin, MonoToStereoPluginParams};

const SR: f64 = 48_000.0;
const FRAMES: usize = 128;

fn mono_signal_strategy(frames: usize) -> impl Strategy<Value = Vec<f32>> {
    prop::collection::vec(-1.0f32..=1.0f32, frames..=frames)
}

fn params_strategy() -> impl Strategy<Value = MonoToStereoPluginParams> {
    (
        0.0f32..=1.0f32,
        any::<bool>(),
        0.0f32..=5.0f32,
        100.0f32..=500.0f32,
        1000.0f32..=5000.0f32,
    )
        .prop_map(
            |(stereo_width, freq_dependent, haas_delay_ms, decor_low_hz, decor_high_hz)| {
                MonoToStereoPluginParams {
                    stereo_width,
                    freq_dependent,
                    haas_delay_ms,
                    decor_low_hz,
                    decor_high_hz,
                }
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn finite_output_across_params(
        params in params_strategy(),
        input in mono_signal_strategy(FRAMES),
    ) {
        let mut plugin = MonoToStereoPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut output = vec![0.0f32; FRAMES * 2];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "mono-to-stereo produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        params in params_strategy(),
        input in mono_signal_strategy(FRAMES),
    ) {
        let mut plugin = MonoToStereoPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(SR).unwrap();

        let ctx = ProcessContext::new(SR, FRAMES);
        let mut out1 = vec![0.0f32; FRAMES * 2];
        plugin.process(&input, &mut out1, &ctx).unwrap();

        let mut extra = vec![0.0f32; FRAMES * 2];
        plugin.process(&input, &mut extra, &ctx).unwrap();

        plugin.reset();
        let mut out2 = vec![0.0f32; FRAMES * 2];
        plugin.process(&input, &mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2, "output after reset() differed from fresh state");
    }

    #[test]
    fn silence_in_produces_zero_out(params in params_strategy()) {
        let mut plugin = MonoToStereoPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(SR).unwrap();

        let input = vec![0.0f32; FRAMES];
        let mut output = vec![1.0f32; FRAMES * 2];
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
    fn zero_width_and_zero_haas_duplicates_mono(
        freq_dependent in any::<bool>(),
        input in mono_signal_strategy(FRAMES),
    ) {
        let params = MonoToStereoPluginParams {
            stereo_width: 0.0,
            freq_dependent,
            haas_delay_ms: 0.0,
            ..MonoToStereoPluginParams::default()
        };
        let mut plugin = MonoToStereoPlugin::try_from_params(1, params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut output = vec![0.0f32; FRAMES * 2];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        for (frame, &x) in input.iter().enumerate() {
            let l = output[frame * 2];
            let r = output[frame * 2 + 1];
            prop_assert!(
                (l - x).abs() < 1e-6 && (r - x).abs() < 1e-6,
                "frame {frame}: expected ({x}, {x}), got ({l}, {r})"
            );
        }
    }

    #[test]
    fn parameter_roundtrip(
        stereo_width in 0.0f32..=1.0f32,
        haas_delay_ms in 0.0f32..=5.0f32,
        decor_low_hz in 100.0f32..=500.0f32,
        decor_high_hz in 1000.0f32..=5000.0f32,
        freq_dependent in any::<bool>(),
    ) {
        // Structural parameters are configured at construction time and readable via get_parameter.
        let init_params = MonoToStereoPluginParams {
            decor_low_hz,
            decor_high_hz,
            freq_dependent,
            ..MonoToStereoPluginParams::default()
        };
        let mut plugin = MonoToStereoPlugin::try_from_params(1, init_params).unwrap();
        plugin.initialize(SR).unwrap();

        match plugin.get_parameter(&ParameterId::from("decor_low_hz")) {
            Some(ParameterValue::Float(got)) => prop_assert!((got - decor_low_hz).abs() < 1e-4),
            other => prop_assert!(false, "expected Float for decor_low_hz, got {other:?}"),
        }
        match plugin.get_parameter(&ParameterId::from("decor_high_hz")) {
            Some(ParameterValue::Float(got)) => prop_assert!((got - decor_high_hz).abs() < 1e-4),
            other => prop_assert!(false, "expected Float for decor_high_hz, got {other:?}"),
        }
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("freq_dependent")),
            Some(ParameterValue::Bool(freq_dependent))
        );

        // Runtime-automatable parameters round-trip through set_parameter / get_parameter.
        for (key, val) in [
            ("stereo_width", stereo_width),
            ("haas_delay_ms", haas_delay_ms),
        ] {
            plugin
                .set_parameter(ParameterId::from(key), ParameterValue::Float(val))
                .unwrap();
            match plugin.get_parameter(&ParameterId::from(key)) {
                Some(ParameterValue::Float(got)) => {
                    prop_assert!(
                        (got - val).abs() < 1e-5,
                        "parameter {key} roundtrip mismatch: set {val}, got {got}"
                    );
                }
                other => prop_assert!(false, "expected Float for {key}, got {other:?}"),
            }
        }
    }
}

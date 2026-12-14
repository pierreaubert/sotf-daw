// Property-based tests for sotf-plugin-stereo-imager.
//
// Invariants exercised:
//   - Finite stereo output for randomized valid parameters and finite inputs in [-1, 1].
//   - Parameter set/get round-trip for every exposed parameter.
//   - reset() determinism: processing the same block after reset() yields identical output.
//   - Silence-in produces zero output.
//   - Dry mix (mix = 0) and unity width (all widths = 1, mono_bass = false) pass input through unchanged.
//   - Zero global width collapses stereo output to mono (L == R).

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, ParametricInPlacePlugin, ProcessContext};
use sotf_plugin_stereo_imager::{StereoImagerPlugin, StereoImagerPluginParams};

const SR: f64 = 48_000.0;
const FRAMES: usize = 128;

fn stereo_signal_strategy(frames: usize) -> impl Strategy<Value = Vec<f32>> {
    prop::collection::vec(-1.0f32..=1.0f32, (frames * 2)..=(frames * 2))
}

fn params_strategy() -> impl Strategy<Value = StereoImagerPluginParams> {
    (
        0.0f32..=2.0f32,
        80.0f32..=1000.0f32,
        1000.0f32..=10000.0f32,
        0.0f32..=2.0f32,
        0.0f32..=2.0f32,
        0.0f32..=2.0f32,
        any::<bool>(),
        0.0f32..=1.0f32,
    )
        .prop_map(
            |(
                width,
                low_mid_freq,
                mid_high_freq,
                low_width,
                mid_width,
                high_width,
                mono_bass,
                mix,
            )| StereoImagerPluginParams {
                width,
                low_mid_freq,
                mid_high_freq,
                low_width,
                mid_width,
                high_width,
                mono_bass,
                mix,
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
        input in stereo_signal_strategy(FRAMES),
    ) {
        let mut plugin = StereoImagerPlugin::try_new(2, params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut buf = input;
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "stereo imager produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        params in params_strategy(),
        input in stereo_signal_strategy(FRAMES),
    ) {
        let mut plugin = StereoImagerPlugin::try_new(2, params).unwrap();
        plugin.initialize(SR).unwrap();

        let ctx = ProcessContext::new(SR, FRAMES);
        let mut out1 = input.clone();
        plugin.process_in_place(&mut out1, &ctx).unwrap();

        let mut extra = input.clone();
        plugin.process_in_place(&mut extra, &ctx).unwrap();

        plugin.reset();
        let mut out2 = input;
        plugin.process_in_place(&mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2, "output after reset() differed from fresh state");
    }

    #[test]
    fn silence_in_produces_zero_out(params in params_strategy()) {
        let mut plugin = StereoImagerPlugin::try_new(2, params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut buf = vec![0.0f32; FRAMES * 2];
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            buf.iter().all(|&s| s == 0.0),
            "silence input produced non-zero output: max={}",
            buf.iter().copied().map(f32::abs).fold(0.0f32, f32::max)
        );
    }

    #[test]
    fn dry_and_unity_passthrough(
        low_mid_freq in 80.0f32..=1000.0f32,
        mid_high_freq in 1000.0f32..=10000.0f32,
        dry_only in any::<bool>(),
        input in stereo_signal_strategy(FRAMES),
    ) {
        let params = if dry_only {
            StereoImagerPluginParams {
                width: 1.8,
                low_mid_freq,
                mid_high_freq,
                low_width: 0.2,
                mid_width: 1.5,
                high_width: 2.0,
                mono_bass: true,
                mix: 0.0,
            }
        } else {
            StereoImagerPluginParams {
                width: 1.0,
                low_mid_freq,
                mid_high_freq,
                low_width: 1.0,
                mid_width: 1.0,
                high_width: 1.0,
                mono_bass: false,
                mix: 1.0,
            }
        };
        let mut plugin = StereoImagerPlugin::try_new(2, params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut buf = input.clone();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        for (i, (&got, &expected)) in buf.iter().zip(input.iter()).enumerate() {
            prop_assert!(
                (got - expected).abs() < 1e-5,
                "passthrough mismatch at sample {i}: got {got}, expected {expected}"
            );
        }
    }

    #[test]
    fn zero_width_collapses_to_mono(
        low_mid_freq in 80.0f32..=1000.0f32,
        mid_high_freq in 1000.0f32..=10000.0f32,
        low_width in 0.0f32..=2.0f32,
        mid_width in 0.0f32..=2.0f32,
        high_width in 0.0f32..=2.0f32,
        input in stereo_signal_strategy(FRAMES),
    ) {
        let params = StereoImagerPluginParams {
            width: 0.0,
            low_mid_freq,
            mid_high_freq,
            low_width,
            mid_width,
            high_width,
            mono_bass: false,
            mix: 1.0,
        };
        let mut plugin = StereoImagerPlugin::try_new(2, params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut buf = input;
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        for frame in 0..FRAMES {
            let l = buf[frame * 2];
            let r = buf[frame * 2 + 1];
            prop_assert!(
                (l - r).abs() < 1e-5,
                "width=0 should produce mono at frame {frame}: L={l}, R={r}"
            );
        }
    }

    #[test]
    fn parameter_roundtrip(
        width in 0.0f32..=2.0f32,
        low_mid_freq in 80.0f32..=1000.0f32,
        mid_high_freq in 1000.0f32..=10000.0f32,
        low_width in 0.0f32..=2.0f32,
        mid_width in 0.0f32..=2.0f32,
        high_width in 0.0f32..=2.0f32,
        mono_bass in any::<bool>(),
        mix in 0.0f32..=1.0f32,
    ) {
        let mut plugin = StereoImagerPlugin::new(2, StereoImagerPluginParams::default());
        plugin.initialize(SR).unwrap();

        let float_cases = [
            ("width", width),
            ("low_mid_freq", low_mid_freq),
            ("mid_high_freq", mid_high_freq),
            ("low_width", low_width),
            ("mid_width", mid_width),
            ("high_width", high_width),
            ("mix", mix),
        ];
        for (key, val) in float_cases {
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

        plugin
            .set_parameter(ParameterId::from("mono_bass"), ParameterValue::Bool(mono_bass))
            .unwrap();
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("mono_bass")),
            Some(ParameterValue::Bool(mono_bass))
        );
    }
}

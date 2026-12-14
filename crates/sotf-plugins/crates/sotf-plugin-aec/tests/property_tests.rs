// Property-based tests for sotf-plugin-aec.
//
// Invariants exercised:
//   - Finite mono output for randomized valid echo_tail_ms, step_size, post_filter_enabled, and 2ch (mic+ref) inputs in [-1, 1].
//   - reset() determinism: processing the same multi-block stream after reset() yields identical output.
//   - Silence-in produces exact zero output.
//   - Parameter round-trip for live post_filter_enabled and readback for structural echo_tail_ms / step_size.
//   - Silent far-end reference (ch1 = 0) with finite near-end mic (ch0) remains finite and bounded.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_aec::{AecPlugin, AecPluginParams};

const SR: f64 = 48_000.0;
// 3 x 256-sample PBFDAF blocks so adaptation and post-filter execute across multiple hops.
const FRAMES: usize = 768;

fn params_strategy() -> impl Strategy<Value = AecPluginParams> {
    (50.0f64..=500.0f64, 0.1f64..=0.9f64, any::<bool>()).prop_map(
        |(echo_tail_ms, step_size, post_filter_enabled)| AecPluginParams {
            echo_tail_ms,
            step_size,
            post_filter_enabled,
            residual_suppression: None,
        },
    )
}

fn deterministic_mic_ref(frames: usize, seed: u64, mic_scale: f32, ref_scale: f32) -> Vec<f32> {
    let mut state = seed.wrapping_add(0xA076_1D64_78BD_642F);
    let mut buf = Vec::with_capacity(frames * 2);
    for _ in 0..frames {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let m = (((state >> 40) as f32) / ((1u32 << 24) as f32) * 2.0 - 1.0) * mic_scale;
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let r = (((state >> 40) as f32) / ((1u32 << 24) as f32) * 2.0 - 1.0) * ref_scale;
        buf.push(m);
        buf.push(r);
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
    fn finite_output_across_params(
        params in params_strategy(),
        seed in any::<u64>(),
        mic_scale in 0.0f32..=1.0f32,
        ref_scale in 0.0f32..=1.0f32,
    ) {
        let mut plugin = AecPlugin::from_params(SR, params).unwrap();
        prop_assert_eq!(plugin.input_channels(), 2);
        prop_assert_eq!(plugin.output_channels(), 1);

        let input = deterministic_mic_ref(FRAMES, seed, mic_scale, ref_scale);
        let mut output = vec![0.0f32; FRAMES];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "AEC produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        params in params_strategy(),
        seed in any::<u64>(),
    ) {
        let mut plugin = AecPlugin::from_params(SR, params).unwrap();
        let input = deterministic_mic_ref(FRAMES, seed, 0.7, 0.7);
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
        let mut plugin = AecPlugin::from_params(SR, params).unwrap();
        let input = vec![0.0f32; FRAMES * 2];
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
    fn silent_reference_preserves_bounded_finite_near_end(
        params in params_strategy(),
        seed in any::<u64>(),
        mic_scale in 0.05f32..=0.9f32,
    ) {
        let mut plugin = AecPlugin::from_params(SR, params).unwrap();
        let input = deterministic_mic_ref(FRAMES, seed, mic_scale, 0.0);
        let mut output = vec![0.0f32; FRAMES];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        let max_abs = output.iter().copied().map(f32::abs).fold(0.0f32, f32::max);
        prop_assert!(
            output.iter().all(|s| s.is_finite()) && max_abs <= mic_scale * 2.0 + 1e-3,
            "silent reference caused unbounded output: max_abs={max_abs}, mic_scale={mic_scale}"
        );
    }

    #[test]
    fn parameter_roundtrip(
        echo_tail_ms in 50.0f64..=500.0f64,
        step_size in 0.1f64..=0.9f64,
        initial_post_filter in any::<bool>(),
        toggled_post_filter in any::<bool>(),
    ) {
        let params = AecPluginParams {
            echo_tail_ms,
            step_size,
            post_filter_enabled: initial_post_filter,
            residual_suppression: None,
        };
        let mut plugin = AecPlugin::from_params(SR, params).unwrap();

        match plugin.get_parameter(&ParameterId::from("echo_tail_ms")) {
            Some(ParameterValue::Float(got)) => {
                prop_assert!((got - echo_tail_ms as f32).abs() < 1e-3);
            }
            other => prop_assert!(false, "expected Float for echo_tail_ms, got {other:?}"),
        }
        match plugin.get_parameter(&ParameterId::from("step_size")) {
            Some(ParameterValue::Float(got)) => {
                prop_assert!((got - step_size as f32).abs() < 1e-4);
            }
            other => prop_assert!(false, "expected Float for step_size, got {other:?}"),
        }

        plugin
            .set_parameter(
                ParameterId::from("post_filter_enabled"),
                ParameterValue::Bool(toggled_post_filter),
            )
            .unwrap();
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("post_filter_enabled")),
            Some(ParameterValue::Bool(toggled_post_filter))
        );
    }
}

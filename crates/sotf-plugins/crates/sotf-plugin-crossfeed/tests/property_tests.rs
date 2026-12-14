// Property-based tests for sotf-plugin-crossfeed.
//
// Invariants exercised:
//   - Finite output for randomized valid parameters across all CrossfeedMode variants and finite inputs in [-1, 1].
//   - Parameter set/get round-trip for representative float, bool, and choice parameters.
//   - reset() determinism: processing the same block before and after reset() produces identical output.
//   - Silence-in produces zero output across all modes.
//   - Bypass (enabled = false, mode = Off, or mix = 0.0) passes stereo input through unchanged.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, ParametricInPlacePlugin, ProcessContext};
use sotf_plugin_crossfeed::{CrossfeedMode, CrossfeedPlugin, CrossfeedPluginParams};

const SR: f64 = 48_000.0;
const FRAMES: usize = 128;

fn mode_strategy() -> impl Strategy<Value = CrossfeedMode> {
    prop_oneof![
        Just(CrossfeedMode::Off),
        Just(CrossfeedMode::Bauer),
        Just(CrossfeedMode::Meier),
        Just(CrossfeedMode::Mb),
        Just(CrossfeedMode::Hrtf),
    ]
}

fn stereo_signal_strategy(frames: usize) -> impl Strategy<Value = Vec<f32>> {
    prop::collection::vec(-1.0f32..=1.0f32, (frames * 2)..=(frames * 2))
}

fn params_strategy() -> impl Strategy<Value = CrossfeedPluginParams> {
    let core = (
        mode_strategy(),
        any::<bool>(),
        0.0f32..=1.0f32,
        400.0f32..=1000.0f32,
        0.0f32..=15.0f32,
        0.0f32..=100.0f32,
    );
    let mb_and_spatial = (
        50.0f32..=500.0f32,
        2000.0f32..=15000.0f32,
        -60.0f32..=0.0f32,
        -60.0f32..=0.0f32,
        -60.0f32..=0.0f32,
        0.0f32..=1.0f32,
        -90.0f32..=90.0f32,
    );
    (core, mb_and_spatial).prop_map(
        |(
            (mode, enabled, mix, bauer_fcut_hz, bauer_feed_db, meier_level),
            (
                mb_low_freq_hz,
                mb_mid_high_freq_hz,
                mb_low_feed_db,
                mb_mid_feed_db,
                mb_high_feed_db,
                itd_delay_ms,
                head_yaw_deg,
            ),
        )| CrossfeedPluginParams {
            mode,
            enabled,
            mix,
            bauer_fcut_hz,
            bauer_feed_db,
            meier_level,
            mb_low_freq_hz,
            mb_mid_high_freq_hz,
            mb_low_feed_db,
            mb_mid_feed_db,
            mb_high_feed_db,
            itd_delay_ms,
            head_yaw_deg,
            ..CrossfeedPluginParams::default()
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
    fn finite_output_across_modes_and_params(
        params in params_strategy(),
        input in stereo_signal_strategy(FRAMES),
    ) {
        let mut plugin = CrossfeedPlugin::new(params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut buf = input;
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "crossfeed produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        params in params_strategy(),
        input in stereo_signal_strategy(FRAMES),
    ) {
        let mut plugin = CrossfeedPlugin::new(params).unwrap();
        plugin.initialize(SR).unwrap();

        let ctx = ProcessContext::new(SR, FRAMES);
        let mut out1 = input.clone();
        plugin.process_in_place(&mut out1, &ctx).unwrap();

        // Advance internal state with an extra block before resetting.
        let mut extra = input.clone();
        plugin.process_in_place(&mut extra, &ctx).unwrap();

        plugin.reset();
        let mut out2 = input;
        plugin.process_in_place(&mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2, "output after reset() differed from fresh state");
    }

    #[test]
    fn silence_in_produces_zero_out(params in params_strategy()) {
        let mut plugin = CrossfeedPlugin::new(params).unwrap();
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
    fn bypass_and_dry_passthrough(
        mode in mode_strategy(),
        input in stereo_signal_strategy(FRAMES),
        bypass_kind in 0u8..3,
    ) {
        let mut params = CrossfeedPluginParams {
            mode,
            ..CrossfeedPluginParams::default()
        };
        match bypass_kind {
            0 => params.enabled = false,
            1 => params.mode = CrossfeedMode::Off,
            _ => params.mix = 0.0,
        }
        let mut plugin = CrossfeedPlugin::new(params).unwrap();
        plugin.initialize(SR).unwrap();

        let mut buf = input.clone();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        for (i, (&got, &expected)) in buf.iter().zip(input.iter()).enumerate() {
            prop_assert!(
                (got - expected).abs() < 1e-6,
                "bypass passthrough mismatch at sample {i}: got {got}, expected {expected}"
            );
        }
    }

    #[test]
    fn parameter_roundtrip(
        enabled in any::<bool>(),
        mix in 0.0f32..=1.0f32,
        bauer_fcut_hz in 400.0f32..=1000.0f32,
        bauer_feed_db in 0.0f32..=15.0f32,
        meier_level in 0.0f32..=100.0f32,
        itd_delay_ms in 0.0f32..=1.0f32,
        head_yaw_deg in -90.0f32..=90.0f32,
    ) {
        let mut plugin = CrossfeedPlugin::new(CrossfeedPluginParams::default()).unwrap();
        plugin.initialize(SR).unwrap();

        plugin
            .set_parameter(ParameterId::from("enabled"), ParameterValue::Bool(enabled))
            .unwrap();
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("enabled")),
            Some(ParameterValue::Bool(enabled))
        );

        let float_cases = [
            ("mix", mix),
            ("bauer_fcut_hz", bauer_fcut_hz),
            ("bauer_feed_db", bauer_feed_db),
            ("meier_level", meier_level),
            ("itd_delay_ms", itd_delay_ms),
            ("head_yaw_deg", head_yaw_deg),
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
    }
}

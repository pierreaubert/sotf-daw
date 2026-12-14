// Property-based tests for sotf-plugin-aae.
//
// Invariants exercised:
//   - Finite multichannel output for randomized valid parameters, speaker layouts, room presets, and stereo inputs in [-1, 1].
//   - reset() determinism: processing the same block after reset() yields identical output.
//   - Silence-in produces exact zero output across all channels.
//   - Bypass mode passes stereo input cleanly to FL/FR and mutes remaining channels.
//   - Parameter set/get round-trip for live float and bool parameters.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_aae::params::AaePluginParams;
use sotf_plugin_aae::AaePlugin;

const SR: f64 = 48_000.0;
const FRAMES: usize = 256;

fn speaker_config_strategy() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("5.0"),
        Just("5.1"),
        Just("7.1"),
        Just("5.1.2"),
        Just("5.1.4"),
        Just("7.1.4"),
    ]
}

fn room_preset_strategy() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        Just("small"),
        Just("medium"),
        Just("large"),
        Just("cathedral"),
    ]
}

fn params_strategy() -> impl Strategy<Value = AaePluginParams> {
    let room = (
        speaker_config_strategy(),
        room_preset_strategy(),
        0.2f32..=3.0f32,
        0.3f32..=6.0f32,
        0.8f32..=2.0f32,
        0.2f32..=1.0f32,
        0.0f32..=100.0f32,
    );
    let levels = (
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
    );
    let flags = (
        any::<bool>(),
        0.0f32..=12.0f32,
        0.0f32..=12.0f32,
        any::<bool>(),
        0u8..3, // 0 = normal, 1 = solo_early, 2 = solo_late
    );

    (room, levels, flags).prop_map(
        |(
            (speaker_config, room_preset, room_size, rt60, bass_ratio, treble_ratio, pre_delay_ms),
            (
                dry_level,
                er_level,
                late_level,
                lfe_level,
                mod_depth,
                er_mod_depth,
                input_diffusion,
                envelopment,
                height_amount,
            ),
            (content_aware, dialogue_attenuation_db, safety_limit_db, bypass, solo_mode),
        )| AaePluginParams {
            speaker_config: speaker_config.to_owned(),
            room_size,
            rt60,
            bass_ratio,
            treble_ratio,
            pre_delay_ms,
            room_preset: room_preset.to_owned(),
            dry_level,
            er_level,
            late_level,
            lfe_level,
            mod_depth,
            er_mod_depth,
            input_diffusion,
            envelopment,
            height_amount,
            content_aware,
            dialogue_attenuation_db,
            safety_limit_db,
            auto_gain_enabled: false,
            bypass,
            solo_early: solo_mode == 1,
            solo_late: solo_mode == 2,
            ..AaePluginParams::default()
        },
    )
}

fn deterministic_stereo_input(frames: usize, seed: u64, scale: f32) -> Vec<f32> {
    let mut state = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut buf = Vec::with_capacity(frames * 2);
    for _ in 0..(frames * 2) {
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
    fn finite_output_across_params(
        params in params_strategy(),
        seed in any::<u64>(),
        scale in 0.0f32..=1.0f32,
    ) {
        let mut plugin = AaePlugin::try_from_params(params).unwrap();
        plugin.initialize(SR).unwrap();

        let out_ch = plugin.output_channels();
        let input = deterministic_stereo_input(FRAMES, seed, scale);
        let mut output = vec![0.0f32; FRAMES * out_ch];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "AAE produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        params in params_strategy(),
        seed in any::<u64>(),
    ) {
        let mut plugin = AaePlugin::try_from_params(params).unwrap();
        plugin.initialize(SR).unwrap();

        let out_ch = plugin.output_channels();
        let input = deterministic_stereo_input(FRAMES, seed, 0.75);
        let ctx = ProcessContext::new(SR, FRAMES);

        let mut out1 = vec![0.0f32; FRAMES * out_ch];
        plugin.process(&input, &mut out1, &ctx).unwrap();

        let mut extra = vec![0.0f32; FRAMES * out_ch];
        plugin.process(&input, &mut extra, &ctx).unwrap();

        plugin.reset();
        let mut out2 = vec![0.0f32; FRAMES * out_ch];
        plugin.process(&input, &mut out2, &ctx).unwrap();

        prop_assert_eq!(out1, out2, "output after reset() differed from fresh state");
    }

    #[test]
    fn silence_in_produces_zero_out(params in params_strategy()) {
        let mut plugin = AaePlugin::try_from_params(params).unwrap();
        plugin.initialize(SR).unwrap();

        let out_ch = plugin.output_channels();
        let input = vec![0.0f32; FRAMES * 2];
        let mut output = vec![1.0f32; FRAMES * out_ch];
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
    fn bypass_routes_stereo_to_front_lr(
        speaker_config in speaker_config_strategy(),
        seed in any::<u64>(),
    ) {
        let params = AaePluginParams {
            speaker_config: speaker_config.to_owned(),
            bypass: true,
            ..AaePluginParams::default()
        };
        let mut plugin = AaePlugin::try_from_params(params).unwrap();
        plugin.initialize(SR).unwrap();

        let out_ch = plugin.output_channels();
        let input = deterministic_stereo_input(FRAMES, seed, 0.9);
        let mut output = vec![0.0f32; FRAMES * out_ch];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        for frame in 0..FRAMES {
            let l_in = input[frame * 2];
            let r_in = input[frame * 2 + 1];
            let l_out = output[frame * out_ch];
            let r_out = output[frame * out_ch + 1];
            prop_assert!(
                (l_out - l_in).abs() < 1e-5 && (r_out - r_in).abs() < 1e-5,
                "bypass mismatch on FL/FR at frame {frame}: got ({l_out}, {r_out}), expected ({l_in}, {r_in})"
            );
            for ch in 2..out_ch {
                prop_assert!(
                    output[frame * out_ch + ch].abs() < 1e-6,
                    "bypass non-FL/FR channel {ch} should be silent at frame {frame}, got {}",
                    output[frame * out_ch + ch]
                );
            }
        }
    }

    #[test]
    fn parameter_roundtrip(
        room_size in 0.2f32..=3.0f32,
        rt60 in 0.3f32..=6.0f32,
        pre_delay_ms in 0.0f32..=100.0f32,
        dry_level in 0.0f32..=1.0f32,
        er_level in 0.0f32..=1.0f32,
        late_level in 0.0f32..=1.0f32,
        lfe_level in 0.0f32..=1.0f32,
        envelopment in 0.0f32..=1.0f32,
        bypass in any::<bool>(),
        content_aware in any::<bool>(),
    ) {
        let mut plugin = AaePlugin::try_from_params(AaePluginParams::default()).unwrap();
        plugin.initialize(SR).unwrap();

        let float_cases = [
            ("room_size", room_size),
            ("rt60", rt60),
            ("pre_delay_ms", pre_delay_ms),
            ("dry_level", dry_level),
            ("er_level", er_level),
            ("late_level", late_level),
            ("lfe_level", lfe_level),
            ("envelopment", envelopment),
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

        for (key, val) in [("bypass", bypass), ("content_aware", content_aware)] {
            plugin
                .set_parameter(ParameterId::from(key), ParameterValue::Bool(val))
                .unwrap();
            prop_assert_eq!(
                plugin.get_parameter(&ParameterId::from(key)),
                Some(ParameterValue::Bool(val))
            );
        }
    }
}

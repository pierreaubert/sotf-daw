// Property-based tests for sotf-plugin-upmixer.
//
// Invariants exercised:
//   - Finite multichannel output across randomized speaker layouts, gains, decorrelation modes, subharmonic synth, HR direct, and stereo inputs in [-1, 1].
//   - reset() determinism: processing the same multi-hop block after reset() yields identical output.
//   - Silence-in produces zero/near-zero output across all surround channels.
//   - bypass_all_processing passes stereo L/R through cleanly to FL/FR and silences other channels.
//   - Parameter set/get round-trip for live float and bool parameters.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_upmixer::{UpmixerPlugin, UpmixerPluginParams};

const SR: f64 = 48_000.0;
const FFT_SIZE: usize = 512;
// Exceeds FFT_SIZE latency so STFT overlap-add, decorrelation, and surround extraction execute.
const FRAMES: usize = FFT_SIZE * 2;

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

fn params_strategy() -> impl Strategy<Value = UpmixerPluginParams> {
    let gains = (
        speaker_config_strategy(),
        0.0f32..=2.0f32,
        0.0f32..=2.0f32,
        0.0f32..=2.0f32,
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
        0.0f32..=2.0f32,
        0.0f32..=2.0f32,
    );
    let features = (
        0usize..=1usize,
        any::<bool>(),
        0.0f32..=1.0f32,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
    );

    (gains, features).prop_map(
        |(
            (
                speaker_config,
                gain_front_direct,
                gain_front_ambient,
                gain_rear_ambient,
                stereo_width,
                center_spread,
                lfe_gain,
                height_gain,
            ),
            (
                decorrelation_mode,
                enable_subharmonic_synth,
                subharmonic_gain,
                enable_hr_direct,
                bypass_decorrelation,
                bypass_transient_detection,
            ),
        )| {
            let mut params = UpmixerPluginParams::default();
            params.core.fft_size = FFT_SIZE;
            speaker_config.clone_into(&mut params.core.speaker_config);
            params.core.enable_hr_direct = enable_hr_direct;
            params.gains.gain_front_direct = gain_front_direct;
            params.gains.gain_front_ambient = gain_front_ambient;
            params.gains.gain_rear_ambient = gain_rear_ambient;
            params.gains.stereo_width = stereo_width;
            params.gains.center_spread = center_spread;
            params.gains.lfe_gain = lfe_gain;
            params.height.height_gain = height_gain;
            params.decorrelation.decorrelation_mode = decorrelation_mode;
            params.subharmonic.enable_subharmonic_synth = enable_subharmonic_synth;
            params.subharmonic.subharmonic_gain = subharmonic_gain;
            params.bypass.bypass_decorrelation = bypass_decorrelation;
            params.bypass.bypass_transient_detection = bypass_transient_detection;
            params
        },
    )
}

fn deterministic_stereo_input(frames: usize, seed: u64, scale: f32) -> Vec<f32> {
    let mut state = seed.wrapping_add(0x517C_C1B7_2722_0A95);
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
        cases: 16,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn finite_output_across_params(
        params in params_strategy(),
        seed in any::<u64>(),
        scale in 0.0f32..=1.0f32,
    ) {
        let mut plugin = UpmixerPlugin::from_params(params);
        plugin.initialize(SR).unwrap();
        prop_assert_eq!(plugin.input_channels(), 2);

        let out_ch = plugin.output_channels();
        let input = deterministic_stereo_input(FRAMES, seed, scale);
        let mut output = vec![0.0f32; FRAMES * out_ch];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "upmixer produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        params in params_strategy(),
        seed in any::<u64>(),
    ) {
        let mut plugin = UpmixerPlugin::from_params(params);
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

        for (i, (&a, &b)) in out1.iter().zip(out2.iter()).enumerate() {
            prop_assert_eq!(
                a, b,
                "output after reset() differed at sample {} (frame {}, ch {}): first={}, after_reset={}",
                i, i / out_ch, i % out_ch, a, b
            );
        }
    }

    #[test]
    fn silence_in_produces_zero_out(params in params_strategy()) {
        let mut plugin = UpmixerPlugin::from_params(params);
        plugin.initialize(SR).unwrap();

        let out_ch = plugin.output_channels();
        let input = vec![0.0f32; FRAMES * 2];
        let mut output = vec![1.0f32; FRAMES * out_ch];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        let max_abs = output.iter().copied().map(f32::abs).fold(0.0f32, f32::max);
        prop_assert!(
            max_abs < 1e-6,
            "silence input produced non-zero output: max={max_abs}"
        );
    }

    #[test]
    fn bypass_all_processing_passes_stereo_to_front_lr(
        speaker_config in speaker_config_strategy(),
        seed in any::<u64>(),
    ) {
        let mut params = UpmixerPluginParams::default();
        params.core.fft_size = FFT_SIZE;
        speaker_config.clone_into(&mut params.core.speaker_config);
        params.bypass.bypass_all_processing = true;

        let mut plugin = UpmixerPlugin::from_params(params);
        plugin.initialize(SR).unwrap();

        let out_ch = plugin.output_channels();
        let input = deterministic_stereo_input(128, seed, 0.9);
        let mut output = vec![0.0f32; 128 * out_ch];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, 128))
            .unwrap();

        for frame in 0..128 {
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
                    "bypass non-FL/FR channel {ch} should be silent at frame {frame}"
                );
            }
        }
    }

    #[test]
    fn parameter_roundtrip(
        gain_front_direct in 0.0f32..=2.0f32,
        gain_front_ambient in 0.0f32..=2.0f32,
        gain_rear_ambient in 0.0f32..=2.0f32,
        stereo_width in 0.0f32..=1.0f32,
        center_spread in 0.0f32..=1.0f32,
        lfe_gain in 0.0f32..=2.0f32,
        height_gain in 0.0f32..=2.0f32,
        subharmonic_gain in 0.0f32..=1.0f32,
        enable_subharmonic_synth in any::<bool>(),
    ) {
        let mut params = UpmixerPluginParams::default();
        params.core.fft_size = FFT_SIZE;
        let mut plugin = UpmixerPlugin::from_params(params);
        plugin.initialize(SR).unwrap();

        let float_cases = [
            ("gain_front_direct", gain_front_direct),
            ("gain_front_ambient", gain_front_ambient),
            ("gain_rear_ambient", gain_rear_ambient),
            ("stereo_width", stereo_width),
            ("center_spread", center_spread),
            ("lfe_gain", lfe_gain),
            ("height_gain", height_gain),
            ("subharmonic_gain", subharmonic_gain),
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
            .set_parameter(
                ParameterId::from("enable_subharmonic_synth"),
                ParameterValue::Bool(enable_subharmonic_synth),
            )
            .unwrap();
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("enable_subharmonic_synth")),
            Some(ParameterValue::Bool(enable_subharmonic_synth))
        );
    }
}

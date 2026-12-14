// Property-based tests for sotf-plugin-binaural.
//
// Invariants exercised:
//   - Finite stereo output across randomized input channel counts (1, 2, 6, 8), externalization, near-field, diffuse-field EQ, crossfade mode, and late reverb settings.
//   - reset() determinism: processing the same multi-hop block after reset() yields identical output.
//   - Silence-in produces zero/near-zero stereo output.
//   - Parameter set/get round-trip for live binaural and head-tracking parameters.

use proptest::prelude::*;
use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_binaural::{BinauralDecoderParams, BinauralDecoderPlugin, RoomModel};

const SR: f64 = 48_000.0;
const FFT_SIZE: usize = 512;
// Exceeds FFT_SIZE latency so overlap-add HRTF convolution, reflections, and late reverb emit processed audio.
const FRAMES: usize = FFT_SIZE * 2;

fn input_channels_strategy() -> impl Strategy<Value = usize> {
    prop_oneof![Just(1usize), Just(2usize), Just(6usize), Just(8usize)]
}

fn params_strategy() -> impl Strategy<Value = BinauralDecoderParams> {
    (
        input_channels_strategy(),
        0.0f32..=1.0f32,
        0.0f32..=1.0f32,
        any::<bool>(),
        0usize..=1usize,
        10.0f32..=500.0f32,
        any::<bool>(),
        0.0f32..=1.0f32,
        0.1f32..=5.0f32,
        0.0f32..=1.0f32,
    )
        .prop_map(
            |(
                input_channels,
                externalization,
                near_field_strength,
                diffuse_field_eq,
                crossfade_mode,
                crossfade_ms,
                late_reverb_enabled,
                late_reverb_mix,
                late_reverb_rt60,
                late_reverb_damping,
            )| BinauralDecoderParams {
                hrtf_file: String::new(),
                fft_size: FFT_SIZE,
                input_channels,
                externalization,
                near_field_strength,
                diffuse_field_eq,
                lfe_crossover: 120.0,
                lfe_distance: 2.0,
                lfe_level: 0.0,
                room_model: RoomModel::default(),
                srir_file: String::new(),
                hrtf_database_dir: String::new(),
                head_width_cm: 15.0,
                ear_height_cm: 10.0,
                crossfade_mode,
                crossfade_ms,
                late_reverb_enabled,
                late_reverb_mix,
                late_reverb_rt60,
                late_reverb_damping,
            },
        )
}

fn deterministic_multichannel_input(frames: usize, channels: usize, seed: u64, scale: f32) -> Vec<f32> {
    let mut state = seed.wrapping_add(0x94D0_49BB_1331_11EB);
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
        let in_ch = params.input_channels;
        let mut plugin = BinauralDecoderPlugin::from_params(params);
        plugin.initialize(SR).unwrap();
        prop_assert_eq!(plugin.input_channels(), in_ch);
        prop_assert_eq!(plugin.output_channels(), 2);

        let input = deterministic_multichannel_input(FRAMES, in_ch, seed, scale);
        let mut output = vec![0.0f32; FRAMES * 2];
        plugin
            .process(&input, &mut output, &ProcessContext::new(SR, FRAMES))
            .unwrap();

        prop_assert!(
            output.iter().all(|s| s.is_finite()),
            "binaural decoder produced non-finite output"
        );
    }

    #[test]
    fn reset_produces_identical_output(
        params in params_strategy(),
        seed in any::<u64>(),
    ) {
        let in_ch = params.input_channels;
        let mut plugin = BinauralDecoderPlugin::from_params(params);
        plugin.initialize(SR).unwrap();

        let input = deterministic_multichannel_input(FRAMES, in_ch, seed, 0.7);
        let ctx = ProcessContext::new(SR, FRAMES);

        let mut out1 = vec![0.0f32; FRAMES * 2];
        plugin.process(&input, &mut out1, &ctx).unwrap();

        let mut extra = vec![0.0f32; FRAMES * 2];
        plugin.process(&input, &mut extra, &ctx).unwrap();

        plugin.reset();
        let mut out2 = vec![0.0f32; FRAMES * 2];
        plugin.process(&input, &mut out2, &ctx).unwrap();

        for (i, (&a, &b)) in out1.iter().zip(out2.iter()).enumerate() {
            prop_assert_eq!(
                a, b,
                "output after reset() differed at sample {} (frame {}): first={}, after_reset={}",
                i, i / 2, a, b
            );
        }
    }

    #[test]
    fn silence_in_produces_zero_out(params in params_strategy()) {
        let in_ch = params.input_channels;
        let mut plugin = BinauralDecoderPlugin::from_params(params);
        plugin.initialize(SR).unwrap();

        let input = vec![0.0f32; FRAMES * in_ch];
        let mut output = vec![1.0f32; FRAMES * 2];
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
    fn parameter_roundtrip(
        externalization in 0.0f32..=1.0f32,
        crossfade_mode in 0i32..=1i32,
        crossfade_ms in 10.0f32..=500.0f32,
        late_reverb_enabled in any::<bool>(),
        late_reverb_mix in 0.0f32..=1.0f32,
        late_reverb_rt60 in 0.1f32..=5.0f32,
        late_reverb_damping in 0.0f32..=1.0f32,
        head_yaw_deg in -180.0f32..=180.0f32,
        head_pitch_deg in -180.0f32..=180.0f32,
        head_roll_deg in -180.0f32..=180.0f32,
    ) {
        let params = BinauralDecoderParams {
            hrtf_file: String::new(),
            fft_size: FFT_SIZE,
            input_channels: 2,
            externalization: 0.0,
            near_field_strength: 0.0,
            diffuse_field_eq: false,
            lfe_crossover: 120.0,
            lfe_distance: 2.0,
            lfe_level: 0.0,
            room_model: RoomModel::default(),
            srir_file: String::new(),
            hrtf_database_dir: String::new(),
            head_width_cm: 15.0,
            ear_height_cm: 10.0,
            crossfade_mode: 0,
            crossfade_ms: 50.0,
            late_reverb_enabled: false,
            late_reverb_mix: 0.3,
            late_reverb_rt60: 1.0,
            late_reverb_damping: 0.3,
        };
        let mut plugin = BinauralDecoderPlugin::from_params(params);
        plugin.initialize(SR).unwrap();

        let float_cases = [
            ("externalization", externalization),
            ("crossfade_ms", crossfade_ms),
            ("late_reverb_mix", late_reverb_mix),
            ("late_reverb_rt60", late_reverb_rt60),
            ("late_reverb_damping", late_reverb_damping),
            ("head_yaw_deg", head_yaw_deg),
            ("head_pitch_deg", head_pitch_deg),
            ("head_roll_deg", head_roll_deg),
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
                ParameterId::from("crossfade_mode"),
                ParameterValue::Int(crossfade_mode),
            )
            .unwrap();
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("crossfade_mode")),
            Some(ParameterValue::Int(crossfade_mode))
        );

        plugin
            .set_parameter(
                ParameterId::from("late_reverb_enabled"),
                ParameterValue::Bool(late_reverb_enabled),
            )
            .unwrap();
        prop_assert_eq!(
            plugin.get_parameter(&ParameterId::from("late_reverb_enabled")),
            Some(ParameterValue::Bool(late_reverb_enabled))
        );
    }
}

// Property-based tests for sotf-plugin-dither.
//
// Invariants exercised:
//   - Finite output across all bit depths (16/20/24), noise shaping, dither types, and seeds.
//   - Quantization error bound for round/truncate without noise shaping (<= 1 LSB).
//   - Positive seed reproducibility and reset() determinism.
//   - Silence preservation for round/truncate modes without noise shaping.
//   - Parameter round-trip and params::Params serde round-trip.

use proptest::prelude::*;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_dither::{DitherPlugin, DitherPluginParams, params::Params};

fn fast_config() -> ProptestConfig {
    ProptestConfig {
        cases: 48,
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

proptest! {
    #![proptest_config(fast_config())]

    #[test]
    fn finite_output_randomized_params(
        channels in 1usize..=4usize,
        bit_depth in 0usize..=2usize,
        noise_shaping in any::<bool>(),
        dither_type in 0usize..=2usize,
        seed in 1u32..=1_000_000u32,
        samples in prop::collection::vec(-1.0f32..=1.0f32, 64 * 4),
    ) {
        let params = DitherPluginParams {
            bit_depth,
            noise_shaping,
            dither_type,
            seed,
        };
        let mut plugin = DitherPlugin::from_params(channels, params);
        plugin.initialize(48_000.0).unwrap();

        let frames = 64;
        let mut buf = samples[..frames * channels].to_vec();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, frames))
            .unwrap();

        prop_assert!(
            buf.iter().all(|s| s.is_finite()),
            "DitherPlugin produced non-finite output"
        );
    }

    #[test]
    fn quantization_error_bounded_without_shaping(
        bit_depth in 0usize..=2usize,
        dither_type in 1usize..=2usize, // 1 = None (round), 2 = Truncate
        input in prop::collection::vec(-0.99f32..=0.99f32, 128),
    ) {
        let bits: u32 = match bit_depth {
            0 => 16,
            1 => 20,
            _ => 24,
        };
        let lsb = 1.0f32 / (1u32 << (bits - 1)) as f32;

        let params = DitherPluginParams {
            bit_depth,
            noise_shaping: false,
            dither_type,
            seed: 42,
        };
        let mut plugin = DitherPlugin::from_params(1, params);
        plugin.initialize(48_000.0).unwrap();

        let mut buf = input.clone();
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 128))
            .unwrap();

        let max_err = lsb + 1e-6;
        for (i, (&inp, &out)) in input.iter().zip(buf.iter()).enumerate() {
            prop_assert!(
                (out - inp).abs() <= max_err,
                "quantization error exceeded 1 LSB ({lsb}) at sample {i}: in={inp}, out={out}"
            );
        }
    }

    #[test]
    fn positive_seed_is_deterministic_and_reset_reproducible(
        bit_depth in 0usize..=2usize,
        noise_shaping in any::<bool>(),
        dither_type in 0usize..=2usize,
        seed in 1u32..=1_000_000u32,
        input in prop::collection::vec(-0.95f32..=0.95f32, 128),
    ) {
        let params = DitherPluginParams {
            bit_depth,
            noise_shaping,
            dither_type,
            seed,
        };
        let mut p1 = DitherPlugin::from_params(2, params.clone());
        p1.initialize(48_000.0).unwrap();
        let mut p2 = DitherPlugin::from_params(2, params);
        p2.initialize(48_000.0).unwrap();

        let ctx = ProcessContext::new(48_000, 64);
        let mut out1 = input.clone();
        let mut out2 = input.clone();
        p1.process_in_place(&mut out1, &ctx).unwrap();
        p2.process_in_place(&mut out2, &ctx).unwrap();
        prop_assert_eq!(&out1, &out2, "same positive seed must yield identical output");

        // Advance p1 further, reset, and verify it reproduces out1 identically.
        let mut scratch = input.clone();
        p1.process_in_place(&mut scratch, &ctx).unwrap();
        p1.reset();
        let mut out3 = input;
        p1.process_in_place(&mut out3, &ctx).unwrap();
        prop_assert_eq!(out1, out3, "reset() must restore deterministic seed stream");
    }

    #[test]
    fn silence_preservation_without_tpdf(
        bit_depth in 0usize..=2usize,
        dither_type in 1usize..=2usize,
        noise_shaping in any::<bool>(),
    ) {
        let params = DitherPluginParams {
            bit_depth,
            noise_shaping,
            dither_type,
            seed: 1,
        };
        let mut plugin = DitherPlugin::from_params(2, params);
        plugin.initialize(48_000.0).unwrap();

        let mut buf = vec![0.0f32; 128];
        plugin
            .process_in_place(&mut buf, &ProcessContext::new(48_000, 64))
            .unwrap();

        prop_assert!(
            buf.iter().all(|&s| s == 0.0),
            "silence without TPDF dither must stay exact zero"
        );
    }

    #[test]
    fn parameter_round_trip(
        bit_depth in 0i32..=2i32,
        noise_shaping in any::<bool>(),
        dither_type in 0i32..=2i32,
    ) {
        let mut plugin = DitherPlugin::new(2);
        plugin.initialize(48_000.0).unwrap();

        plugin.parametric_set_parameter(ParameterId::from("bit_depth"), ParameterValue::Int(bit_depth)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("noise_shaping"), ParameterValue::Bool(noise_shaping)).unwrap();
        plugin.parametric_set_parameter(ParameterId::from("dither_type"), ParameterValue::Int(dither_type)).unwrap();

        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("bit_depth")), Some(ParameterValue::Int(bit_depth)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("noise_shaping")), Some(ParameterValue::Bool(noise_shaping)));
        prop_assert_eq!(plugin.parametric_get_parameter(&ParameterId::from("dither_type")), Some(ParameterValue::Int(dither_type)));
    }

    #[test]
    fn params_serde_round_trip(
        bit_depth in 0usize..=2usize,
        noise_shaping in any::<bool>(),
        dither_type in 0usize..=2usize,
        seed in 0u32..=2_147_483_647u32,
    ) {
        let original = Params {
            bit_depth,
            noise_shaping,
            dither_type,
            seed,
        };
        let json = serde_json::to_string(&original).unwrap();
        let restored: Params = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(original.bit_depth, restored.bit_depth);
        prop_assert_eq!(original.noise_shaping, restored.noise_shaping);
        prop_assert_eq!(original.dither_type, restored.dither_type);
        prop_assert_eq!(original.seed, restored.seed);
    }
}

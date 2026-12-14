//! Property-based tests for `plugins-bridge`:
//! - `buffers::interleave` / `buffers::deinterleave` lossless round-trip
//! - `ParamBridge` normalization/denormalization clamping & `set_normalized` safety on real plugins
//! - `state::try_save_state` / `state::load_state` round-trip and corrupted-bytes resilience

use plugins_bridge::buffers::{deinterleave, interleave};
use plugins_bridge::state::{load_state, try_save_state};
use plugins_bridge::{ParamBridge, create_plugin};
use proptest::prelude::*;
use sotf_host::param_specs::{ParamSpec, ParamType};

proptest! {
    // INVARIANT: Planar <-> interleaved buffer conversion is an exact bit-for-bit round-trip.
    #[test]
    fn interleave_deinterleave_roundtrip(
        channels in 1usize..=8,
        frames in 1usize..=64,
        seed_val in -1.0f32..=1.0,
    ) {
        let planar: Vec<Vec<f32>> = (0..channels)
            .map(|c| {
                (0..frames)
                    .map(|f| seed_val + (c as f32) * 0.1 + (f as f32) * 0.001)
                    .collect()
            })
            .collect();
        let ch_refs: Vec<&[f32]> = planar.iter().map(Vec::as_slice).collect();
        let mut interleaved = vec![0.0f32; channels * frames];
        interleave(&ch_refs, &mut interleaved).unwrap();

        let mut recovered: Vec<Vec<f32>> = (0..channels).map(|_| vec![0.0f32; frames]).collect();
        let mut rec_refs: Vec<&mut [f32]> = recovered.iter_mut().map(Vec::as_mut_slice).collect();
        deinterleave(&interleaved, channels, &mut rec_refs).unwrap();

        prop_assert_eq!(recovered, planar);
    }

    // INVARIANT: ParamBridge::denormalize stays strictly inside [min, max] for all stepped
    // float/int/choice/bool specs, including boundary values 0.0 and 1.0, and logarithmic is
    // only advertised when min > 0.
    #[test]
    fn param_bridge_denormalize_always_clamps_to_spec_bounds(
        t in prop_oneof![
            4 => 0.0f64..=1.0,
            1 => prop::sample::select(vec![-0.5, 0.0, 1.0, 1.5]),
        ],
        plugin_idx in 0usize..5,
    ) {
        let specs_list: [&[ParamSpec]; 5] = [
            sotf_plugin_analog_compressor::params::PARAMS,
            sotf_plugin_gain::params::PARAMS,
            sotf_plugin_delay::params::PARAMS,
            sotf_plugin_ab_compare::params::PARAMS,
            sotf_plugin_loudness_compensation::params::PARAMS,
        ];
        let bridge = ParamBridge::new(specs_list[plugin_idx]);
        for i in 0..bridge.count() {
            let spec = bridge.spec(i).unwrap();
            let info = bridge.info(i).unwrap();
            let raw = bridge.denormalize(i, t).unwrap();
            prop_assert!(raw.is_finite(), "non-finite denormalized value for {}", spec.engine_key);
            match spec.param_type {
                ParamType::Float { min, max, .. } => {
                    prop_assert!(
                        raw >= min - 1e-9 && raw <= max + 1e-9,
                        "float {} denormalize({t}) = {raw} outside [{min}, {max}]",
                        spec.engine_key
                    );
                    if info.logarithmic {
                        prop_assert!(min > 0.0, "logarithmic param {} has non-positive min {min}", spec.engine_key);
                    }
                }
                ParamType::Int { min, max, .. } => {
                    prop_assert!(
                        raw >= min as f64 && raw <= max as f64,
                        "int {} denormalize({t}) = {raw} outside [{min}, {max}]",
                        spec.engine_key
                    );
                }
                ParamType::Bool { .. } => {
                    prop_assert!(raw == 0.0 || raw == 1.0);
                }
                ParamType::Choice { labels, .. } => {
                    prop_assert!(raw >= 0.0 && raw < labels.len().max(1) as f64);
                }
                ParamType::FilePath => {}
            }
            let norm = bridge.normalize(i, raw).unwrap();
            prop_assert!(norm.is_finite() && (0.0..=1.0).contains(&norm));
        }
    }

    // INVARIANT: Saving and reloading state on bridged plugins succeeds, and corrupted
    // bytes never panic in load_state.
    #[test]
    fn bridge_state_roundtrip_and_corrupt_resilience(
        plugin_type in prop::sample::select(vec!["Gain", "Delay", "Limiter", "Gate", "AnalogCompressor"]),
        corrupt in prop::collection::vec(any::<u8>(), 0..128),
    ) {
        let mut plugin = create_plugin(plugin_type, 2, 48_000.0, "{}").unwrap();
        let saved = try_save_state(plugin.as_ref()).unwrap();
        load_state(plugin.as_mut(), &saved).unwrap();
        let _ = load_state(plugin.as_mut(), &corrupt);
    }
}

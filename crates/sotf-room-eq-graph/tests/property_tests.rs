//! Property-based tests for `sotf-room-eq-graph`.
//!
//! Verifies DAG validity, polarity inversion accuracy, channel isolation,
//! multi-driver branch lowering, and finite DSP output across randomized `DspChainOutput`s.

use proptest::prelude::*;
use serde_json::json;
use sotf_audio::engine::build_plugin_graph_host;
use sotf_room_eq_graph::{DspChainOutput, build_room_eq_plugin_graph_config};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    // INVARIANT: Gain + optional polarity inversion on L preserves R verbatim and
    // scales L by +/-10^(gain_db/20).
    #[test]
    fn gain_and_polarity_inversion_exact_and_channel_isolated(
        gain_db in -18.0f64..=12.0,
        invert in any::<bool>(),
        left_in in -0.8f32..=0.8,
        right_in in -0.8f32..=0.8,
    ) {
        let rate = 48_000u32;
        let output: DspChainOutput = serde_json::from_value(json!({
            "version": "1.0",
            "channels": {
                "L": {
                    "channel": "L",
                    "plugins": [{
                        "plugin_type": "gain",
                        "parameters": { "gain_db": gain_db, "invert": invert }
                    }]
                },
                "R": {
                    "channel": "R",
                    "plugins": []
                }
            },
            "global_plugins": []
        }))
        .unwrap();

        let graph = build_room_eq_plugin_graph_config(&output, f64::from(rate)).unwrap();
        prop_assert!(graph.validate().is_ok());

        let (mut host, diags) = build_plugin_graph_host(&graph, rate, 2).unwrap();
        prop_assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");

        // Render enough frames for GainPlugin's parameter smoother to settle when not inverted.
        let frames = 2048usize;
        let mut input = vec![0.0f32; frames * 2];
        for f in 0..frames {
            input[f * 2] = left_in;
            input[f * 2 + 1] = right_in;
        }
        let mut rendered = vec![0.0f32; input.len()];
        let out_frames = host.process(&input, &mut rendered).unwrap();
        prop_assert_eq!(out_frames, frames);
        prop_assert!(rendered.iter().all(|s| s.is_finite()));

        let last = frames - 1;
        let expected_gain = 10.0f32.powf((gain_db as f32) / 20.0) * if invert { -1.0 } else { 1.0 };
        let expected_l = left_in * expected_gain;
        prop_assert!(
            (rendered[last * 2] - expected_l).abs() < 1e-3,
            "L mismatch: got {}, expected {expected_l}",
            rendered[last * 2]
        );
        prop_assert!(
            (rendered[last * 2 + 1] - right_in).abs() < 1e-4,
            "R leaked: got {}, expected {right_in}",
            rendered[last * 2 + 1]
        );
    }

    // INVARIANT: Arbitrary combinations of EQ, delay, gain, and global plugins produce
    // valid acyclic graphs that build and render finite audio.
    #[test]
    fn random_stereo_roomeq_chain_builds_and_renders_finite(
        l_freq in 60.0f64..=8000.0,
        l_gain in -12.0f64..=12.0,
        r_delay_ms in 0.0f64..=10.0,
        global_gain in -12.0f64..=6.0,
        l_invert in any::<bool>(),
    ) {
        let rate = 48_000u32;
        let output: DspChainOutput = serde_json::from_value(json!({
            "version": "1.0",
            "channels": {
                "L": {
                    "channel": "L",
                    "plugins": [
                        {
                            "plugin_type": "eq",
                            "parameters": {
                                "filters": [{
                                    "filter_type": "peak",
                                    "freq": l_freq,
                                    "q": 1.4,
                                    "db_gain": l_gain
                                }]
                            }
                        },
                        {
                            "plugin_type": "gain",
                            "parameters": { "gain_db": -1.5, "invert": l_invert }
                        }
                    ]
                },
                "R": {
                    "channel": "R",
                    "plugins": [
                        {
                            "plugin_type": "delay",
                            "parameters": { "delay_ms": r_delay_ms }
                        }
                    ]
                }
            },
            "global_plugins": [
                {
                    "plugin_type": "gain",
                    "parameters": { "gain_db": global_gain }
                }
            ]
        }))
        .unwrap();

        let graph = build_room_eq_plugin_graph_config(&output, f64::from(rate)).unwrap();
        prop_assert!(graph.validate().is_ok());

        let (mut host, diags) = build_plugin_graph_host(&graph, rate, 2).unwrap();
        prop_assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");

        let frames = 256usize;
        let input: Vec<f32> = (0..frames * 2).map(|i| ((i as f32) * 0.1).sin() * 0.5).collect();
        let mut out = vec![0.0f32; input.len()];
        let n = host.process(&input, &mut out).unwrap();
        prop_assert_eq!(n, frames);
        prop_assert!(out.iter().all(|s| s.is_finite()));
    }

    // INVARIANT: Arbitrary JSON never panics during DspChainOutput deserialization or graph building.
    #[test]
    fn arbitrary_json_never_panics(s in ".*") {
        if let Ok(output) = serde_json::from_str::<DspChainOutput>(&s) {
            let _ = build_room_eq_plugin_graph_config(&output, 48_000.0);
        }
    }
}

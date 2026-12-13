// Rust guideline compliant 2026-10-09
use serde_json::{Value, json};
use sotf_audio::engine::{
    PluginGraphConfig, PluginGraphEdgeConfig, PluginGraphNodeConfig, build_plugin_graph_host,
};
use sotf_room_eq_graph::{DspChainOutput, build_room_eq_plugin_graph_config};

fn render(left: Value, right: Value) -> Vec<f32> {
    const RATE: u32 = 48_000;
    let output: DspChainOutput = serde_json::from_value(json!({
        "version": "1.0",
        "channels": {
            "L": {"channel": "L", "plugins": left},
            "R": {"channel": "R", "plugins": right}
        },
        "global_plugins": []
    }))
    .unwrap();
    let graph = build_room_eq_plugin_graph_config(&output, f64::from(RATE)).unwrap();
    let (mut host, diagnostics) = build_plugin_graph_host(&graph, RATE, 2).unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let mut input = vec![0.0; 16_384];
    input[0] = 0.5;
    input[1] = 0.25;
    let mut result = vec![0.0; input.len()];
    assert_eq!(host.process(&input, &mut result).unwrap(), 8192);
    result
}

#[test]
fn nonlinear_stage_preserves_channel_order_and_gain_order() {
    let stages = [
        ("gain", json!({"gain_db": -6.0})),
        (
            "saturation",
            json!({"drive": 4.0, "mix": 1.0, "use_adaa": false, "dc_blocker_enabled": false}),
        ),
        ("gain", json!({"gain_db": 6.0})),
    ];
    let left = Value::Array(
        stages
            .iter()
            .map(|(kind, params)| json!({"plugin_type": kind, "parameters": params}))
            .collect(),
    );
    let actual = render(left, json!([]));
    let graph = PluginGraphConfig {
        nodes: stages
            .iter()
            .enumerate()
            .map(|(id, (kind, params))| PluginGraphNodeConfig {
                id,
                plugin_type: (*kind).to_owned(),
                parameters: params.clone(),
                input_channels: 1,
                bypassed: false,
            })
            .collect(),
        edges: vec![
            PluginGraphEdgeConfig::new(0, 1),
            PluginGraphEdgeConfig::new(1, 2),
        ],
    };
    let (mut host, diagnostics) = build_plugin_graph_host(&graph, 48_000, 1).unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let mut input = vec![0.0; 8192];
    input[0] = 0.5;
    let mut expected = vec![0.0; 8192];
    assert_eq!(host.process(&input, &mut expected).unwrap(), 8192);
    assert!(expected.iter().any(|sample| sample.abs() > 1e-5));
    for (frame, samples) in actual.as_chunks::<2>().0.iter().enumerate() {
        assert!(
            (samples[0] - expected[frame]).abs() < 1e-5,
            "frame={frame} actual={} expected={}",
            samples[0],
            expected[frame]
        );
    }
    let right: Vec<_> = actual.as_chunks::<2>().0.iter().map(|frame| frame[1]).collect();
    assert_eq!(right.iter().filter(|sample| sample.abs() > 1e-5).count(), 1);
    assert!((right.iter().copied().fold(0.0_f32, f32::max) - 0.25).abs() < 1e-5);
}

#[test]
fn channel_delays_remain_isolated_and_do_not_stack() {
    for (left_ms, right_ms) in [(5.0, 0.0), (0.0, 5.0), (2.0, 5.0)] {
        let delay = |ms: f64| {
            if ms == 0.0 {
                json!([])
            } else {
                json!([{"plugin_type": "delay", "parameters": {"delay_ms": ms}}])
            }
        };
        let result = render(delay(left_ms), delay(right_ms));
        for (channel, (ms, amplitude)) in [(left_ms, 0.5), (right_ms, 0.25)].into_iter().enumerate()
        {
            let expected_frame = (ms * 48.0) as usize;
            for (frame, samples) in result.as_chunks::<2>().0.iter().enumerate() {
                let expected = if frame == expected_frame {
                    amplitude
                } else {
                    0.0
                };
                assert!(
                    (samples[channel] - expected).abs() < 1e-5,
                    "channel={channel} frame={frame} got={} expected={expected}",
                    samples[channel]
                );
            }
        }
    }
}

#[test]
fn linear_gain_invert_inverts_polarity_in_main_and_driver_chains() {
    const RATE: u32 = 48_000;

    // 1) Main channel chain with `"invert": true` (with unity and -6 dB gain).
    let main_result = render(
        json!([{"plugin_type": "gain", "parameters": {"gain_db": 0.0, "invert": true}}]),
        json!([{"plugin_type": "gain", "parameters": {"gain_db": -6.0, "invert": true}}]),
    );
    let expected_right = -0.25 * 10.0_f32.powf(-6.0 / 20.0);
    assert!(
        (main_result[0] - (-0.5)).abs() < 1e-4,
        "main L inverted gain expected -0.5, got {}",
        main_result[0]
    );
    assert!(
        (main_result[1] - expected_right).abs() < 1e-4,
        "main R inverted -6dB gain expected {expected_right}, got {}",
        main_result[1]
    );

    // 2) Driver branch chain with `"invert": true`.
    let output: DspChainOutput = serde_json::from_value(json!({
        "version": "1.0",
        "channels": {
            "L": {
                "channel": "L",
                "plugins": [],
                "drivers": [{
                    "name": "woofer",
                    "index": 0,
                    "plugins": [{"plugin_type": "gain", "parameters": {"gain_db": 0.0, "invert": true}}]
                }]
            },
            "R": {"channel": "R", "plugins": []}
        },
        "global_plugins": []
    }))
    .unwrap();
    let graph = build_room_eq_plugin_graph_config(&output, f64::from(RATE)).unwrap();
    let (mut host, diagnostics) = build_plugin_graph_host(&graph, RATE, 2).unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let mut input = vec![0.0; 16_384];
    input[0] = 0.5;
    input[1] = 0.25;
    let mut driver_result = vec![0.0; input.len()];
    assert_eq!(host.process(&input, &mut driver_result).unwrap(), 8192);
    assert!(
        (driver_result[0] - (-0.5)).abs() < 1e-4,
        "driver L inverted gain expected -0.5, got {}",
        driver_result[0]
    );
    assert!(
        (driver_result[1] - 0.25).abs() < 1e-4,
        "driver R non-inverted expected 0.25, got {}",
        driver_result[1]
    );
}

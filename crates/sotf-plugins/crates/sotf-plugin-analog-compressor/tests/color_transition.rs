use sotf_host::{ParameterValue, ParametricInPlacePluginAdapter};
use sotf_plugin_analog_compressor::{AnalogCompressorPlugin, AnalogCompressorPluginParams};

#[test]
fn host_color_off_is_continuous_and_settles_to_dry_core() {
    let make = |color| {
        let plugin = AnalogCompressorPlugin::from_params(
            1,
            AnalogCompressorPluginParams {
                analog_color: color,
                analog_drive: 24.0,
                ..Default::default()
            },
        )
        .unwrap();
        let mut host = sotf_host::host::DawHost::new(1, 48_000);
        host.add_plugin(Box::new(ParametricInPlacePluginAdapter::new(plugin)))
            .unwrap();
        host.settle_graph_mutations().unwrap();
        host
    };
    let mut actual = make(1.0);
    let mut reference = make(0.0);
    let warm = vec![0.25; 8192];
    let mut warm_out = vec![0.0; warm.len()];
    actual.process(&warm, &mut warm_out).unwrap();
    reference.process(&warm, &mut warm_out).unwrap();
    actual
        .set_plugin_parameter_at(0, "analog_color", ParameterValue::Float(0.0), 64)
        .unwrap();
    let input = vec![0.25; 1024];
    let mut out = vec![0.0; input.len()];
    let mut expected = out.clone();
    actual.process(&input, &mut out).unwrap();
    reference.process(&input, &mut expected).unwrap();
    let step = (out[64] - out[63]).abs();
    println!("compressor color-off boundary step={step}");
    assert!(step < 0.01, "boundary step={step}");
    for (a, b) in out[600..].iter().zip(&expected[600..]) {
        assert!((a - b).abs() < 1e-5, "settled actual={a}, expected={b}");
    }
}

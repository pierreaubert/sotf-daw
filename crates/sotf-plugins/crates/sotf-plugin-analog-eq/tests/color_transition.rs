use sotf_host::{ParameterValue, ParametricInPlacePluginAdapter};
use sotf_plugin_analog_eq::{AnalogEqPlugin, AnalogEqPluginParams};

#[test]
fn host_color_off_does_not_jump_at_automation_sample() {
    let plugin = AnalogEqPlugin::from_params(
        1,
        AnalogEqPluginParams {
            analog_color: 1.0,
            analog_drive: 24.0,
            ..Default::default()
        },
    )
    .unwrap();
    let mut host = sotf_host::host::DawHost::new(1, 48_000);
    host.add_plugin(Box::new(ParametricInPlacePluginAdapter::new(plugin)))
        .unwrap();
    let mut warm = vec![0.0; 4096];
    host.settle_graph_mutations().unwrap();
    host.process(&vec![0.25; 4096], &mut warm).unwrap();
    host.set_plugin_parameter_at(0, "analog_color", ParameterValue::Float(0.0), 64)
        .unwrap();
    let mut output = vec![0.0; 1024];
    host.process(&vec![0.25; 1024], &mut output).unwrap();
    let step = (output[64] - output[63]).abs();
    println!("host color-to-zero boundary step={step}");
    assert!(step < 0.01, "color automation produced step {step}");
    assert!(
        output[600..]
            .iter()
            .all(|value| (*value - 0.25).abs() < 1e-5)
    );
}

#[test]
fn host_rejects_live_model_replacement_without_changing_audio() {
    let make = || {
        let plugin = AnalogEqPlugin::from_params(
            1,
            AnalogEqPluginParams {
                analog_color: 1.0,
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
    let mut host = make();
    let mut reference = make();
    let input = vec![0.25; 2048];
    let mut output = vec![0.0; input.len()];
    let mut expected = output.clone();
    host.process(&input, &mut output).unwrap();
    reference.process(&input, &mut expected).unwrap();
    assert_eq!(output, expected);
    assert!(
        host.set_plugin_parameter_at(
            0,
            "analog_model",
            ParameterValue::String("Static".into()),
            0
        )
        .is_err()
    );
    host.process(&input, &mut output).unwrap();
    reference.process(&input, &mut expected).unwrap();
    assert_eq!(output, expected);
}

use super::*;
use plugins_bridge::ParamBridge;
use sotf_host::plugin::ProcessContext;

#[test]
fn downmix_fresh_activation_accepts_valid_edge_pairs_at_common_rates() {
    let bridge = ParamBridge::new(crate::wrapper::get_param_specs("Downmix"));
    let mut infos = (0..bridge.count())
        .filter_map(|i| bridge.info(i))
        .collect::<Vec<_>>();
    if infos.is_empty() {
        let plugin = plugins_bridge::create_plugin("Downmix", 2, 48_000.0, "{}").unwrap();
        infos.extend(
            plugin
                .parameters()
                .iter()
                .filter_map(crate::wrapper::bridged_info_from_parameter),
        );
    }
    for rate in [44_100.0, 48_000.0] {
        for (low, high) in [(1000.0, 1010.0), (500.0, 1000.0), (1000.0, 1000.0)] {
            let params = DynamicParams::from_infos_for_plugin("Downmix", &infos);
            for (id, value) in [("phase_blend_low_hz", low), ("phase_blend_high_hz", high)] {
                let entry = &params.param_map[id];
                params.float_params[entry.index].set_plain_value_for_initialization(value);
            }
            let mut plugin = super::configuration::create_plugin("Downmix", rate, &params).unwrap();
            plugin.initialize(rate).unwrap();
            params
                .sync_to_plugin_for_activation(plugin.as_mut(), rate)
                .unwrap();
            assert_eq!(
                plugin.get_parameter(&ParameterId::from("phase_blend_low_hz")),
                Some(ParameterValue::Float(low))
            );
            assert_eq!(
                plugin.get_parameter(&ParameterId::from("phase_blend_high_hz")),
                Some(ParameterValue::Float(high))
            );
            let mut output = vec![0.0; 128];
            plugin
                .process(
                    &[0.1; 128],
                    &mut output,
                    &ProcessContext::new(rate as u32, 64),
                )
                .unwrap();
            assert!(output.iter().all(|value| value.is_finite()));
        }
    }
}

#[test]
fn equal_host_pair_applies_live_and_restores() {
    for (name, low_id, high_id, scalar, scalar_value) in [
        (
            "StereoImager",
            "low_mid_freq",
            "mid_high_freq",
            "width",
            0.5,
        ),
        (
            "Downmix",
            "phase_blend_low_hz",
            "phase_blend_high_hz",
            "center_gain_db",
            -6.0,
        ),
    ] {
        let bridge = ParamBridge::new(crate::wrapper::get_param_specs(name));
        let mut infos = (0..bridge.count())
            .filter_map(|i| bridge.info(i))
            .collect::<Vec<_>>();
        let mut plugin = plugins_bridge::create_plugin(name, 2, 48_000.0, "{}").unwrap();
        plugin.initialize(48_000.0).unwrap();
        if infos.is_empty() {
            infos.extend(
                plugin
                    .parameters()
                    .iter()
                    .filter_map(crate::wrapper::bridged_info_from_parameter),
            );
        }
        let params = DynamicParams::from_infos_for_plugin(name, &infos);
        params.sync_to_plugin(plugin.as_mut()).unwrap();
        let mut reference = plugins_bridge::create_plugin(name, 2, 48_000.0, "{}").unwrap();
        reference.initialize(48_000.0).unwrap();
        let get = |plugin: &dyn sotf_host::plugin::Plugin, id| {
            plugin.get_parameter(&ParameterId::from(id)).unwrap()
        };
        let before = (get(plugin.as_ref(), low_id), get(plugin.as_ref(), high_id));
        let set = |id, value| {
            let entry = &params.param_map[id];
            params.float_params[entry.index].set_plain_value_for_initialization(value);
        };
        set(low_id, 1000.0);
        set(high_id, 1000.0);
        set(scalar, scalar_value);
        params.sync_to_plugin(plugin.as_mut()).unwrap();
        reference
            .set_parameter(
                ParameterId::from(scalar),
                ParameterValue::Float(scalar_value),
            )
            .unwrap();
        for id in [low_id, high_id] {
            reference
                .set_parameter(ParameterId::from(id), ParameterValue::Float(1000.0))
                .unwrap();
        }
        assert_eq!(
            (get(plugin.as_ref(), low_id), get(plugin.as_ref(), high_id)),
            (ParameterValue::Float(1000.0), ParameterValue::Float(1000.0)),
            "{name}: equal pair must apply live"
        );
        let _ = before;
        assert_eq!(params.value(low_id), Some(ParameterValue::Float(1000.0)));
        assert_eq!(params.value(high_id), Some(ParameterValue::Float(1000.0)));
        let snapshot = |low, high| PluginState {
            version: String::new(),
            params: [
                (low_id.into(), NativeParamValue::F32(low)),
                (high_id.into(), NativeParamValue::F32(high)),
            ]
            .into(),
            fields: BTreeMap::new(),
        };
        assert!(params.validate_ordered_frequency_restore(&snapshot(1000.0, 1000.0)));
        assert!(params.validate_ordered_frequency_restore(&snapshot(500.0, 1000.0)));
        assert!(params.validate_state(&snapshot(1000.0, 1000.0), true, false, Some(48_000.0)));
        assert!(params.validate_state(&snapshot(500.0, 1000.0), true, false, Some(48_000.0)));
        assert_eq!(
            get(plugin.as_ref(), scalar),
            ParameterValue::Float(scalar_value)
        );
        let input: Vec<_> = (0..4096)
            .flat_map(|frame| {
                let sample = (frame as f32 * 0.09).sin() * 0.1;
                [sample, -sample]
            })
            .collect();
        let mut output = vec![0.0; input.len()];
        plugin
            .process(&input, &mut output, &ProcessContext::new(48_000, 4096))
            .unwrap();
        assert!(output.iter().all(|value| value.is_finite()));
        assert!(output.iter().any(|value| value.abs() > 1e-6));
        let mut expected = vec![0.0; input.len()];
        reference
            .process(&input, &mut expected, &ProcessContext::new(48_000, 4096))
            .unwrap();
        assert_eq!(output, expected, "{name}: equal pair audio mismatch");
        params
            .sync_to_plugin_for_activation(plugin.as_mut(), 48_000.0)
            .unwrap();
        set(high_id, 2000.0);
        params.sync_to_plugin(plugin.as_mut()).unwrap();
        assert_eq!(get(plugin.as_ref(), low_id), ParameterValue::Float(1000.0));
        assert_eq!(get(plugin.as_ref(), high_id), ParameterValue::Float(2000.0));
        set(high_id, 1000.0);
        params.sync_to_plugin(plugin.as_mut()).unwrap();
        set(low_id, 500.0);
        params.sync_to_plugin(plugin.as_mut()).unwrap();
        assert_eq!(get(plugin.as_ref(), low_id), ParameterValue::Float(500.0));
        assert_eq!(get(plugin.as_ref(), high_id), ParameterValue::Float(1000.0));
    }
}

#[test]
fn activation_constructs_with_requested_frequency_at_actual_rate() {
    for (name, id, requested, config) in [
        (
            "Crossfeed",
            "mb_mid_high_freq_hz",
            2000.0,
            r#"{"mb_mid_high_freq_hz":2000}"#,
        ),
        (
            "StereoImager",
            "mid_high_freq",
            1000.0,
            r#"{"mid_high_freq":1000}"#,
        ),
        ("DeEsser", "frequency", 2000.0, r#"{"frequency":2000}"#),
    ] {
        let mut direct = plugins_bridge::create_plugin(name, 2, 8000.0, config).unwrap();
        direct.initialize(8000.0).unwrap();

        let mut default = plugins_bridge::create_plugin(name, 2, 48_000.0, "{}").unwrap();
        default.initialize(48_000.0).unwrap();
        let bridge = ParamBridge::new(crate::wrapper::get_param_specs(name));
        let mut infos = (0..bridge.count())
            .filter_map(|i| bridge.info(i))
            .collect::<Vec<_>>();
        if infos.is_empty() {
            infos.extend(
                default
                    .parameters()
                    .iter()
                    .filter_map(crate::wrapper::bridged_info_from_parameter),
            );
        }
        for info in &mut infos {
            info.id = crate::wrapper::legacy_external_param_id(name, &info.id).into_owned();
        }
        let params = DynamicParams::from_infos_for_native_plugin(name, &infos);
        let mut default_at_low_rate = super::configuration::create_plugin(name, 8000.0, &params)
            .unwrap_or_else(|_| panic!("{name} default must construct at 8 kHz"));
        default_at_low_rate.initialize(8000.0).unwrap();
        let entry = &params.param_map[id];
        params.float_params[entry.index].set_plain_value_for_initialization(requested);
        let mut restored = super::configuration::create_plugin(name, 8000.0, &params).unwrap();
        restored.initialize(8000.0).unwrap();
        params
            .sync_to_plugin_for_activation(restored.as_mut(), 8000.0)
            .unwrap();
        assert_eq!(
            restored.get_parameter(&ParameterId::from(id)),
            Some(ParameterValue::Float(requested))
        );
        let mut higher_rate = super::configuration::create_plugin(name, 48_000.0, &params).unwrap();
        higher_rate.initialize(48_000.0).unwrap();
        params
            .sync_to_plugin_for_activation(higher_rate.as_mut(), 48_000.0)
            .unwrap();
        assert_eq!(params.value(id), Some(ParameterValue::Float(requested)));
        assert_eq!(
            higher_rate.get_parameter(&ParameterId::from(id)),
            Some(ParameterValue::Float(requested))
        );
    }
}

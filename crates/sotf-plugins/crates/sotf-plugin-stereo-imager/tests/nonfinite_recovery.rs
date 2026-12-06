// Rust guideline compliant 2026-10-09
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::plugin::ProcessContext;
use sotf_plugin_stereo_imager::{StereoImagerPlugin, StereoImagerPluginParams};

#[test]
fn nonfinite_samples_are_silenced_without_poisoning_filter_history() {
    for mix in [0.0, 1.0] {
        let params = StereoImagerPluginParams {
            low_width: 0.5,
            mix,
            ..Default::default()
        };
        let mut actual = StereoImagerPlugin::new(2, params.clone());
        let mut reference = StereoImagerPlugin::new(2, params);
        for plugin in [&mut actual, &mut reference] {
            plugin.initialize(48_000.0).unwrap();
        }
        let context = ProcessContext::new(48_000, 2);
        let mut invalid = [f32::NAN, 0.3, -0.2, f32::INFINITY];
        let mut sanitized = [0.0, 0.3, -0.2, 0.0];
        actual.process_in_place(&mut invalid, &context).unwrap();
        reference
            .process_in_place(&mut sanitized, &context)
            .unwrap();
        assert_eq!(invalid, sanitized);
        let mut actual_next = [0.2, -0.2, -0.1, 0.1];
        let mut reference_next = actual_next;
        actual.process_in_place(&mut actual_next, &context).unwrap();
        reference
            .process_in_place(&mut reference_next, &context)
            .unwrap();
        assert_eq!(actual_next, reference_next);
        assert!(actual_next.iter().all(|sample| sample.is_finite()));
    }
}

#[test]
fn silent_and_decayed_streams_do_not_append_silence() {
    for impulse in [false, true] {
        let params = StereoImagerPluginParams { low_width: 0.5, ..Default::default() };
        let mut plugin = StereoImagerPlugin::new(2, params);
        plugin.initialize(48_000.0).unwrap();
        if impulse {
            plugin.process_in_place(&mut [1.0, -1.0], &ProcessContext::new(48_000, 1)).unwrap();
        }
        let mut silence = vec![0.0; 48_000 * 2];
        plugin.process_in_place(&mut silence, &ProcessContext::new(48_000, 48_000)).unwrap();
        let mut output = [1.0, 2.0];
        let drain = plugin.drain(&mut output, &ProcessContext::new(48_000, 0)).unwrap();
        assert_eq!(drain.frames, 0);
        assert!(drain.complete);
        assert_eq!(output, [1.0, 2.0]);
    }
}

#[test]
fn drain_emits_crossover_response_and_requires_reset() {
    for rate in [48_000, 96_000] {
        let params = StereoImagerPluginParams {
            low_width: 0.5,
            ..Default::default()
        };
        let mut drained = StereoImagerPlugin::new(2, params.clone());
        let mut reference = StereoImagerPlugin::new(2, params);
        for plugin in [&mut drained, &mut reference] {
            plugin.initialize(f64::from(rate)).unwrap();
            plugin
                .process_in_place(&mut [1.0, -1.0], &ProcessContext::new(rate, 1))
                .unwrap();
        }
        let mut output = vec![0.0; 256 * 2];
        let mut expected = output.clone();
        reference
            .process_in_place(&mut expected, &ProcessContext::new(rate, 256))
            .unwrap();
        let result = drained
            .drain(&mut output, &ProcessContext::new(rate, 0))
            .unwrap();
        assert_eq!(result.frames, 256);
        assert!(!result.complete);
        assert_eq!(output, expected);
        assert!(output.iter().any(|sample| sample.abs() > 1e-6));
        assert!(
            drained
                .process_in_place(&mut [0.0, 0.0], &ProcessContext::new(rate, 1))
                .is_err()
        );
        while !drained
            .drain(&mut output, &ProcessContext::new(rate, 0))
            .unwrap()
            .complete
        {}
        assert!(
            drained
                .drain(&mut output, &ProcessContext::new(rate, 0))
                .unwrap()
                .complete
        );
        drained.reset();
        assert!(
            drained
                .process_in_place(&mut [0.0, 0.0], &ProcessContext::new(rate, 1))
                .is_ok()
        );
    }
}

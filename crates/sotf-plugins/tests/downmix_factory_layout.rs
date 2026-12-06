// Rust guideline compliant 2026-10-09
use serde_json::json;
use sotf_plugins::{ProcessContext, create_plugin};

#[test]
fn factory_requires_an_explicit_layout_for_ambiguous_adapted_width() {
    for channels in [8, 10, 12] {
        let result = create_plugin("downmix", &json!({"input_channels": 2}), channels, 48_000);
        assert!(
            result.is_err(),
            "{channels} channels must not select a layout by width"
        );
    }
}

#[test]
fn factory_preserves_explicit_height_and_surround_layouts() {
    for layout in ["5.1.2", "7.1"] {
        let options =
            json!({"input_channels": 2, "input_layout": layout, "phase_coherence": false});
        let direct = json!({"input_channels": 8, "input_layout": layout, "phase_coherence": false});
        let mut adapted = create_plugin("downmix", &options, 8, 48_000).unwrap();
        let mut reference = create_plugin("downmix", &direct, 8, 48_000).unwrap();
        adapted.initialize(48_000.0).unwrap();
        reference.initialize(48_000.0).unwrap();
        for channel in 0..8 {
            adapted.reset();
            reference.reset();
            let mut input = vec![0.0; 8 * 64];
            input[channel] = 0.5;
            let mut actual = vec![0.0; 2 * 64];
            let mut expected = actual.clone();
            let context = ProcessContext::new(48_000, 64);
            adapted.process(&input, &mut actual, &context).unwrap();
            reference.process(&input, &mut expected, &context).unwrap();
            assert_eq!(actual, expected, "{layout}, channel {channel}");
        }
    }
}

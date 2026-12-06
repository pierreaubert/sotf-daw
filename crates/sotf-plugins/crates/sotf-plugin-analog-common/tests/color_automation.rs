use sotf_plugin_analog_common::{AnalogColorStage, MODEL_NAMES};

#[cfg(feature = "qa")]
#[global_allocator]
static ALLOCATOR: sotf_host::test_utils::CountingAlloc = sotf_host::test_utils::CountingAlloc;

fn stage(model: u32, rate: u32) -> AnalogColorStage {
    let mut stage = AnalogColorStage::new(2);
    stage.set_model_id(model).unwrap();
    stage.set_drive_db(12.0).unwrap();
    stage.set_color(1.0).unwrap();
    stage.prepare(rate, 256).unwrap();
    stage
}

#[test]
fn live_color_fade_matches_independent_dry_wet_reference() {
    for rate in [44_100, 48_000, 96_000] {
        for model in 0..MODEL_NAMES.len() as u32 {
            let mut actual = stage(model, rate);
            let mut wet_reference = stage(model, rate);
            let mut warm = vec![0.2; 4096];
            let mut warm_ref = warm.clone();
            actual.process_interleaved(&mut warm, 2048).unwrap();
            wet_reference
                .process_interleaved(&mut warm_ref, 2048)
                .unwrap();
            assert_eq!(warm, warm_ref);
            let input: Vec<_> = (0..4096)
                .map(|i| 0.2 * (i as f32 * 0.037).sin() + if i % 337 == 0 { 0.3 } else { 0.0 })
                .collect();
            let mut output = input.clone();
            let mut wet = input.clone();
            actual.set_color_for_automation(0.0).unwrap();
            actual.process_interleaved(&mut output, 2048).unwrap();
            wet_reference.process_interleaved(&mut wet, 2048).unwrap();
            let fade = (f64::from(rate) * 0.010).round() as usize;
            for frame in 0..2048 {
                let gain = 1.0 - ((frame + 1).min(fade) as f32 / fade as f32);
                for channel in 0..2 {
                    let i = frame * 2 + channel;
                    let expected = input[i] + (wet[i] - input[i]) * gain;
                    assert!(
                        (output[i] - expected).abs() < 0.0002,
                        "rate={rate}, model={model}, frame={frame}, actual={}, expected={expected}",
                        output[i]
                    );
                }
            }
            assert_eq!(&output[fade * 2..], &input[fade * 2..]);
        }
    }
}

#[test]
fn direct_zero_color_remains_immediate_and_safe() {
    let mut stage = stage(0, 48_000);
    let mut warm = vec![0.25; 2048];
    stage.process_interleaved(&mut warm, 1024).unwrap();
    stage.set_color(0.0).unwrap();
    let mut samples = [0.25, -0.5, f32::NAN, f32::INFINITY, 100.0, -100.0];
    stage.process_interleaved(&mut samples, 3).unwrap();
    assert_eq!(samples, [0.25, -0.5, 0.0, 0.0, 16.0, -16.0]);
}

#[test]
fn pre_stream_zero_automation_is_immediately_dry() {
    let mut stage = stage(0, 48_000);
    stage.set_color_for_automation(0.0).unwrap();
    let mut samples = [0.25, -0.5, 0.75, -0.125];
    stage.process_interleaved(&mut samples, 2).unwrap();
    assert_eq!(samples, [0.25, -0.5, 0.75, -0.125]);
}

#[cfg(feature = "qa")]
#[test]
fn color_automation_and_retarget_do_not_allocate() {
    for model in 0..MODEL_NAMES.len() as u32 {
        let mut stage = stage(model, 48_000);
        let mut samples = [0.25; 2048];
        stage.process_interleaved(&mut samples, 1024).unwrap();
        sotf_host::test_utils::assert_no_allocs_or_deallocs("live analog color transition", || {
            stage.set_color_for_automation(0.0).unwrap();
            stage.process_interleaved(&mut samples[..256], 128).unwrap();
            stage.set_color_for_automation(0.75).unwrap();
            stage.process_interleaved(&mut samples[..256], 128).unwrap();
            stage.set_color_for_automation(0.0).unwrap();
            stage.process_interleaved(&mut samples, 1024).unwrap();
        });
    }
}

#[test]
fn interrupted_color_fades_remain_continuous_and_settle_to_exact_dry() {
    for model in 0..MODEL_NAMES.len() as u32 {
        let mut stage = stage(model, 48_000);
        let mut warm = vec![0.25; 4096];
        stage.process_interleaved(&mut warm, 2048).unwrap();
        stage.set_color_for_automation(0.0).unwrap();
        let mut fading = [0.25; 200];
        stage.process_interleaved(&mut fading, 100).unwrap();
        stage.set_color_for_automation(0.75).unwrap();
        let mut reversed = [0.25; 200];
        stage.process_interleaved(&mut reversed, 100).unwrap();
        assert!((reversed[0] - fading[198]).abs() < 0.02, "model={model}");
        stage.set_color_for_automation(0.0).unwrap();
        let mut final_block = [0.25; 1400];
        stage.process_interleaved(&mut final_block, 700).unwrap();
        assert!(
            (final_block[0] - reversed[198]).abs() < 0.02,
            "model={model}"
        );
        assert!(final_block[1000..].iter().all(|sample| *sample == 0.25));
    }
}

#[test]
fn live_fade_keeps_input_safety_rails() {
    let mut stage = stage(0, 48_000);
    let mut warm = [0.25; 64];
    stage.process_interleaved(&mut warm, 32).unwrap();
    stage.set_color_for_automation(0.0).unwrap();
    let mut samples = [f32::NAN, f32::INFINITY, 1000.0, -1000.0];
    stage.process_interleaved(&mut samples, 2).unwrap();
    assert!(
        samples
            .iter()
            .all(|sample| sample.is_finite() && sample.abs() <= 128.0)
    );
}

#[test]
fn interrupted_fades_are_independent_of_host_block_partitioning() {
    fn render(model: u32, block: usize) -> Vec<f32> {
        let mut stage = stage(model, 48_000);
        let mut warm = vec![0.25; 4096];
        stage.process_interleaved(&mut warm, 2048).unwrap();
        let events = [(0, 0.0), (100, 0.75), (180, 0.0), (200, 0.0)];
        let mut output: Vec<_> = (0..2400).map(|i| 0.2 * (i as f32 * 0.031).sin()).collect();
        let mut position = 0;
        let mut event = 0;
        while position < 1200 {
            if event < events.len() && position == events[event].0 {
                stage.set_color_for_automation(events[event].1).unwrap();
                event += 1;
            }
            let end = (position + block)
                .min(1200)
                .min(events.get(event).map_or(1200, |e| e.0));
            stage
                .process_interleaved(&mut output[position * 2..end * 2], end - position)
                .unwrap();
            position = end;
        }
        output
    }
    for model in 0..MODEL_NAMES.len() as u32 {
        let expected = render(model, 1);
        for block in [17, 256, 1200] {
            let actual = render(model, block);
            for (index, (a, b)) in actual.iter().zip(&expected).enumerate() {
                assert!(
                    (a - b).abs() < 1e-5,
                    "model={model}, block={block}, sample={index}: {a} != {b}"
                );
            }
        }
    }
}

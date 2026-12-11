use sotf_host::{ParameterId, ParameterValue, Plugin, ProcessContext};
use sotf_plugin_mono_to_stereo::{MonoToStereoPlugin, MonoToStereoPluginParams};

#[test]
fn delay_retarget_does_not_jump_between_distant_history_samples() {
    for rate in [44_100, 48_000, 96_000] {
        let mut plugin = MonoToStereoPlugin::try_from_params(
            1,
            MonoToStereoPluginParams {
                stereo_width: 0.0,
                haas_delay_ms: 1.0,
                ..Default::default()
            },
        )
        .unwrap();
        plugin.initialize(f64::from(rate)).unwrap();
        let input: Vec<f32> = (0..4096)
            .map(|i| (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin() * 0.5)
            .collect();
        let mut before = vec![0.0; 4096];
        plugin
            .process(
                &input[..2048],
                &mut before,
                &ProcessContext::new(rate, 2048),
            )
            .unwrap();
        plugin
            .set_parameter(
                ParameterId::from("haas_delay_ms"),
                ParameterValue::Float(4.0),
            )
            .unwrap();
        let mut after = vec![0.0; 4096];
        plugin
            .process(&input[2048..], &mut after, &ProcessContext::new(rate, 2048))
            .unwrap();
        let jump = (after[1] - before[4095]).abs();
        assert!(jump < 0.05, "rate={rate}, boundary step={jump}");
    }
}

fn automated_render(rate: u32, width: f32, block_size: usize) -> (Vec<f32>, Vec<f32>) {
    let frames = 6000;
    let events = [
        (2048, 4.0),
        (2201, 0.0),
        (2500, 3.0),
        (2520, 3.0),
        (3600, 1.0),
        (4700, 0.0),
    ];
    let input: Vec<f32> = (0..frames)
        .map(|i| {
            let tone = (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin() * 0.3;
            tone + if i % 701 == 0 { 0.4 } else { 0.0 }
        })
        .collect();
    let mut plugin = MonoToStereoPlugin::try_from_params(
        1,
        MonoToStereoPluginParams {
            stereo_width: width,
            haas_delay_ms: 1.0,
            ..Default::default()
        },
    )
    .unwrap();
    plugin.initialize(f64::from(rate)).unwrap();
    let mut output = vec![0.0; frames * 2];
    let mut offset = 0;
    let mut next_event = 0;
    while offset < frames {
        if next_event < events.len() && events[next_event].0 == offset {
            plugin
                .set_parameter(
                    ParameterId::from("haas_delay_ms"),
                    ParameterValue::Float(events[next_event].1),
                )
                .unwrap();
            next_event += 1;
        }
        let end = (offset + block_size)
            .min(frames)
            .min(events.get(next_event).map_or(frames, |event| event.0));
        plugin
            .process(
                &input[offset..end],
                &mut output[offset * 2..end * 2],
                &ProcessContext::new(rate, end - offset),
            )
            .unwrap();
        offset = end;
    }
    (input, output)
}

#[test]
fn successive_delay_targets_match_independent_reference_and_block_partitions() {
    for rate in [44_100, 48_000, 96_000, 192_000] {
        let (input, actual) = automated_render(rate, 0.0, 17);
        for block_size in [1, 256, 997] {
            assert_eq!(
                automated_render(rate, 0.0, block_size).1,
                actual,
                "rate={rate}, block={block_size}"
            );
        }
        let events = [
            (2048, 4.0_f64),
            (2201, 0.0),
            (2500, 3.0),
            (2520, 3.0),
            (3600, 1.0),
            (4700, 0.0),
        ];
        let mut event = 0;
        let mut delay = (f64::from(rate) * 0.001).round();
        let mut target = delay;
        let mut step = 0.0;
        for (i, sample) in input.iter().enumerate() {
            if event < events.len() && i == events[event].0 {
                let requested = (f64::from(rate) * events[event].1 / 1000.0).round();
                if requested != target {
                    target = requested;
                    step = (target - delay) / (f64::from(rate) * 0.020);
                }
                event += 1;
            }
            if (target - delay).abs() <= step.abs() {
                delay = target;
                step = 0.0;
            } else {
                delay += step;
            }
            let position = i as f64 - delay;
            let index = position.floor() as isize;
            let frac = (position - index as f64) as f32;
            let at = |n: isize| {
                usize::try_from(n)
                    .ok()
                    .and_then(|index| input.get(index).copied())
                    .unwrap_or(0.0)
            };
            let expected = at(index) * (1.0 - frac) + at(index + 1) * frac;
            assert_eq!(actual[2 * i], *sample);
            assert!(
                (actual[2 * i + 1] - expected).abs() < 0.003,
                "rate={rate}, frame={i}, actual={}, expected={expected}",
                actual[2 * i + 1]
            );
        }
        let wide = automated_render(rate, 0.8, 17).1;
        assert_eq!(automated_render(rate, 0.8, 256).1, wide, "wide rate={rate}");
        assert!(wide.iter().all(|value| value.is_finite()));
    }
}

#[test]
fn native_host_sample_accurate_delay_automation_matches_direct_processing() {
    let rate = 48_000;
    let make = || {
        MonoToStereoPlugin::try_from_params(
            1,
            MonoToStereoPluginParams {
                stereo_width: 0.0,
                haas_delay_ms: 1.0,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let mut host = sotf_host::host::DawHost::new(1, rate);
    host.add_plugin(Box::new(make())).unwrap();
    let mut direct = make();
    direct.initialize(f64::from(rate)).unwrap();
    let input: Vec<f32> = (0..3072)
        .map(|i| (std::f32::consts::TAU * 330.0 * i as f32 / rate as f32).sin() * 0.3)
        .collect();
    let mut host_output = vec![0.0; input.len() * 2];
    let mut direct_output = vec![0.0; input.len() * 2];
    host.settle_graph_mutations().unwrap();
    host.process(&input[..2048], &mut host_output[..4096])
        .unwrap();
    direct
        .process(
            &input[..2048],
            &mut direct_output[..4096],
            &ProcessContext::new(rate, 2048),
        )
        .unwrap();
    host.set_plugin_parameter_at(0, "haas_delay_ms", ParameterValue::Float(4.0), 73)
        .unwrap();
    host.process(&input[2048..], &mut host_output[4096..])
        .unwrap();
    direct
        .process(
            &input[2048..2121],
            &mut direct_output[4096..4242],
            &ProcessContext::new(rate, 73),
        )
        .unwrap();
    direct
        .set_parameter(
            ParameterId::from("haas_delay_ms"),
            ParameterValue::Float(4.0),
        )
        .unwrap();
    direct
        .process(
            &input[2121..],
            &mut direct_output[4242..],
            &ProcessContext::new(rate, 951),
        )
        .unwrap();
    assert_eq!(host_output, direct_output);
}

#[test]
fn returning_to_identity_settles_and_reset_uses_requested_delay() {
    for rate in [44_100, 48_000, 96_000, 192_000] {
        let mut plugin = MonoToStereoPlugin::try_from_params(
            1,
            MonoToStereoPluginParams {
                stereo_width: 0.0,
                haas_delay_ms: 5.0,
                ..Default::default()
            },
        )
        .unwrap();
        plugin.initialize(f64::from(rate)).unwrap();
        let frames = (rate / 10) as usize;
        let input: Vec<_> = (0..frames)
            .map(|i| ((i % 197) as f32 - 98.0) / 200.0)
            .collect();
        let mut output = vec![0.0; frames * 2];
        plugin
            .process(&input, &mut output, &ProcessContext::new(rate, frames))
            .unwrap();
        plugin
            .set_parameter(
                ParameterId::from("haas_delay_ms"),
                ParameterValue::Float(0.0),
            )
            .unwrap();
        plugin
            .process(&input, &mut output, &ProcessContext::new(rate, frames))
            .unwrap();
        for i in frames - 100..frames {
            assert_eq!(output[2 * i], input[i]);
            assert_eq!(output[2 * i + 1], input[i]);
        }
        plugin.reset();
        plugin
            .process(&input, &mut output, &ProcessContext::new(rate, frames))
            .unwrap();
        assert!(
            output
                .as_chunks::<2>()
                .0
                .iter()
                .zip(&input)
                .all(|(pair, &sample)| *pair == [sample, sample])
        );
    }
}

#[test]
fn reinitialization_uses_requested_delay_at_the_new_rate() {
    let mut plugin = MonoToStereoPlugin::try_from_params(
        1,
        MonoToStereoPluginParams {
            stereo_width: 0.0,
            haas_delay_ms: 3.0,
            ..Default::default()
        },
    )
    .unwrap();
    for rate in [48_000, 96_000, 44_100] {
        plugin.initialize(f64::from(rate)).unwrap();
        let delay = (rate as f32 * 0.003).round() as usize;
        let frames = delay + 8;
        let mut input = vec![0.0; frames];
        input[0] = 1.0;
        let mut output = vec![0.0; 2 * frames];
        plugin
            .process(&input, &mut output, &ProcessContext::new(rate, frames))
            .unwrap();
        assert_eq!(output[1], 0.0);
        assert_eq!(output[delay * 2 + 1], 1.0, "rate={rate}");
    }
}

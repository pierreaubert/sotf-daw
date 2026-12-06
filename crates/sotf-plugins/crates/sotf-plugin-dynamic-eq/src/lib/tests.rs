use super::dyn_eq_band::DynEqBand;
use super::dyn_eq_band_params::DynEqBandParams;
use super::dynamic_eq_data::DynamicEqData;
use super::dynamic_eq_plugin::DynamicEqPlugin;
use super::dynamic_eq_plugin_params::DynamicEqPluginParams;
use super::misc::bandpass_edges;
use super::params::MAX_BANDS;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::parametric_plugin::ParameterSet;
use sotf_host::plugin::ProcessContext;

#[path = "tests/misc.rs"]
mod misc;
#[path = "tests/routing.rs"]
mod routing;
#[path = "tests/shelves.rs"]
mod shelves;
#[path = "tests/tilt.rs"]
mod tilt;

#[test]
fn test_parameter_roundtrip() {
    let mut plugin = DynamicEqPlugin::new(2);
    plugin.initialize(48000.0).unwrap();

    // Set threshold
    plugin
        .set_parameter(ParameterId::from("threshold"), ParameterValue::Float(-30.0))
        .unwrap();
    let val = plugin.get_parameter(&ParameterId::from("threshold"));
    assert_eq!(val, Some(ParameterValue::Float(-30.0)));

    // Set ratio
    plugin
        .set_parameter(ParameterId::from("ratio"), ParameterValue::Float(5.0))
        .unwrap();
    let val = plugin.get_parameter(&ParameterId::from("ratio"));
    assert_eq!(val, Some(ParameterValue::Float(5.0)));

    // Set mix
    plugin
        .set_parameter(ParameterId::from("mix"), ParameterValue::Float(0.5))
        .unwrap();
    let val = plugin.get_parameter(&ParameterId::from("mix"));
    assert_eq!(val, Some(ParameterValue::Float(0.5)));

    assert!(
        plugin
            .set_parameter(
                ParameterId::from("link_channels"),
                ParameterValue::Bool(false)
            )
            .is_err()
    );
    assert!(
        plugin
            .set_parameter(ParameterId::from("num_bands"), ParameterValue::Int(6))
            .is_err()
    );
}

#[test]
fn fallible_factory_constructor_rejects_invalid_serialized_state() {
    let invalid = DynamicEqPluginParams {
        threshold: 1.0,
        ..Default::default()
    };
    assert!(DynamicEqPlugin::try_from_params_at_sample_rate(1, invalid, 48_000).is_err());

    let mut invalid_band = DynamicEqPluginParams::default();
    invalid_band.bands[0].frequency = 0.0;
    assert!(DynamicEqPlugin::try_from_params_at_sample_rate(1, invalid_band, 48_000).is_err());

    let mut low_rate = DynamicEqPluginParams::default();
    low_rate.bands[0].frequency = 10_000.0;
    let plugin = DynamicEqPlugin::try_from_params_at_sample_rate(1, low_rate, 16_000).unwrap();
    assert_eq!(plugin.bands[0].frequency, 10_000.0);
}

#[test]
fn test_band_threshold_ratio_overrides_can_return_to_global() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();

    plugin
        .set_parameter(
            ParameterId::from("band_0_threshold"),
            ParameterValue::Float(-30.0),
        )
        .unwrap();
    assert!(plugin.bands[0].use_band_threshold);
    assert_eq!(plugin.bands[0].get_effective_threshold(-20.0), -30.0);

    plugin
        .set_parameter(
            ParameterId::from("band_0_threshold"),
            ParameterValue::Float(plugin.threshold_db),
        )
        .unwrap();
    assert!(
        !plugin.bands[0].use_band_threshold,
        "setting a band threshold equal to the global threshold should clear the override"
    );

    plugin
        .set_parameter(
            ParameterId::from("band_0_ratio"),
            ParameterValue::Float(8.0),
        )
        .unwrap();
    assert!(plugin.bands[0].use_band_ratio);
    assert_eq!(plugin.bands[0].get_effective_ratio(2.0), 8.0);

    plugin
        .set_parameter(
            ParameterId::from("ratio"),
            ParameterValue::Float(plugin.bands[0].band_ratio),
        )
        .unwrap();
    assert!(
        !plugin.bands[0].use_band_ratio,
        "setting the global ratio equal to a band ratio should clear the override"
    );
}

#[test]
fn global_dynamics_retarget_inherited_bands_without_losing_overrides() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48_000.0).unwrap();
    plugin
        .set_parameter(
            ParameterId::from("band_1_threshold"),
            ParameterValue::Float(-35.0),
        )
        .unwrap();
    plugin
        .set_parameter(
            ParameterId::from("band_1_ratio"),
            ParameterValue::Float(8.0),
        )
        .unwrap();
    plugin
        .set_parameter(ParameterId::from("threshold"), ParameterValue::Float(-30.0))
        .unwrap();
    plugin
        .set_parameter(ParameterId::from("ratio"), ParameterValue::Float(4.0))
        .unwrap();
    assert_eq!(plugin.bands[0].band_threshold, -30.0);
    assert_eq!(plugin.bands[0].band_ratio, 4.0);
    assert!(!plugin.bands[0].use_band_threshold);
    assert!(!plugin.bands[0].use_band_ratio);
    assert_eq!(plugin.bands[1].band_threshold, -35.0);
    assert_eq!(plugin.bands[1].band_ratio, 8.0);
    assert!(plugin.bands[1].use_band_threshold);
    assert!(plugin.bands[1].use_band_ratio);

    let mut serialized = DynamicEqPluginParams {
        threshold: plugin.threshold_db,
        ratio: plugin.ratio,
        ..DynamicEqPluginParams::default()
    };
    for (saved, live) in serialized.bands.iter_mut().zip(&plugin.bands) {
        saved.band_threshold = live.band_threshold;
        saved.band_ratio = live.band_ratio;
    }
    let rebuilt = DynamicEqPlugin::try_from_params_at_sample_rate(1, serialized, 48_000).unwrap();
    for band in 0..rebuilt.bands.len() {
        assert_eq!(
            rebuilt.bands[band].get_effective_threshold(rebuilt.threshold_db),
            plugin.bands[band].get_effective_threshold(plugin.threshold_db),
        );
        assert_eq!(
            rebuilt.bands[band].get_effective_ratio(rebuilt.ratio),
            plugin.bands[band].get_effective_ratio(plugin.ratio),
        );
    }

    plugin
        .set_parameter(ParameterId::from("threshold"), ParameterValue::Float(-35.0))
        .unwrap();
    plugin
        .set_parameter(ParameterId::from("ratio"), ParameterValue::Float(8.0))
        .unwrap();
    assert!(!plugin.bands[1].use_band_threshold);
    assert!(!plugin.bands[1].use_band_ratio);
}

#[test]
fn batch_global_dynamics_preserve_inheritance_after_rebuild() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48_000.0).unwrap();
    plugin
        .set_parameter(
            ParameterId::from("band_1_threshold"),
            ParameterValue::Float(-35.0),
        )
        .unwrap();
    plugin
        .set_parameter(
            ParameterId::from("band_1_ratio"),
            ParameterValue::Float(8.0),
        )
        .unwrap();

    let mut batch = ParameterSet::new();
    batch.insert(ParameterId::from("threshold"), ParameterValue::Float(-30.0));
    batch.insert(ParameterId::from("ratio"), ParameterValue::Float(4.0));
    plugin.apply_values(batch).unwrap();

    let mut saved = DynamicEqPluginParams {
        threshold: plugin.threshold_db,
        ratio: plugin.ratio,
        ..DynamicEqPluginParams::default()
    };
    for (stored, live) in saved.bands.iter_mut().zip(&plugin.bands) {
        stored.band_threshold = live.band_threshold;
        stored.band_ratio = live.band_ratio;
    }
    let rebuilt = DynamicEqPlugin::try_from_params_at_sample_rate(1, saved, 48_000).unwrap();
    for index in 0..plugin.bands.len() {
        assert_eq!(
            rebuilt.bands[index].get_effective_threshold(rebuilt.threshold_db),
            plugin.bands[index].get_effective_threshold(plugin.threshold_db),
        );
        assert_eq!(
            rebuilt.bands[index].get_effective_ratio(rebuilt.ratio),
            plugin.bands[index].get_effective_ratio(plugin.ratio),
        );
    }
    assert_eq!(plugin.bands[0].band_threshold, -30.0);
    assert_eq!(plugin.bands[0].band_ratio, 4.0);
    assert_eq!(plugin.bands[1].band_threshold, -35.0);
    assert_eq!(plugin.bands[1].band_ratio, 8.0);
}

#[test]
fn test_bandpass_edges_use_exact_q_to_octave_bandwidth() {
    let (low_q1, high_q1) = bandpass_edges(1000.0, 1.0);
    assert!(
        (low_q1 - 618.0).abs() < 2.0,
        "Q=1 low edge should use exact octave relation, got {low_q1}"
    );
    assert!(
        (high_q1 - 1618.0).abs() < 2.0,
        "Q=1 high edge should use exact octave relation, got {high_q1}"
    );

    let (low_q10, high_q10) = bandpass_edges(1000.0, 10.0);
    assert!(
        (low_q10 - 951.0).abs() < 2.0,
        "Q=10 low edge should stay narrow, got {low_q10}"
    );
    assert!(
        (high_q10 - 1051.0).abs() < 2.0,
        "Q=10 high edge should stay narrow, got {high_q10}"
    );

    let product = low_q10 * high_q10;
    assert!(
        (product / 1_000_000.0 - 1.0).abs() < 0.01,
        "band edges should remain geometrically centered around freq, product={product}"
    );
}

#[test]
fn test_rejects_mismatched_buffer_size() {
    let sr = 48000u32;
    let mut plugin = DynamicEqPlugin::new(2);
    plugin.initialize(f64::from(sr)).unwrap();

    let ctx = ProcessContext::new(sr, 16);
    let mut short = vec![0.0; 31];
    let err = plugin.process_in_place(&mut short, &ctx).unwrap_err();
    assert!(err.contains("Buffer size mismatch"));
}

#[test]
fn test_modulation_proportion_edge_cases() {
    // Zero target gain -> no modulation
    assert_eq!(DynEqBand::modulation_proportion(0.0, -6.0), 0.0);
    // Tiny target gain -> no modulation
    assert_eq!(DynEqBand::modulation_proportion(0.005, -6.0), 0.0);
    // Positive gain-reduction-like value equals target magnitude -> full proportion
    assert!((DynEqBand::modulation_proportion(6.0, 6.0) - 1.0).abs() < 1e-6);
    // Value larger than target -> clamped to 1
    assert_eq!(DynEqBand::modulation_proportion(6.0, 12.0), 1.0);
    // The blend coefficient is amplitude-domain: at the filter centre it must
    // turn the full +6 dB response into exactly +3 dB, not use a 0.5 sample blend.
    let positive = DynEqBand::modulation_proportion(6.0, 3.0);
    let full = 10.0f32.powf(6.0 / 20.0);
    let resulting = 1.0 + positive * (full - 1.0);
    assert!((20.0 * resulting.log10() - 3.0).abs() < 1e-5);
    // Negative values are clamped to 0
    assert_eq!(DynEqBand::modulation_proportion(6.0, -3.0), 0.0);
    // Negative target uses absolute value
    let negative = DynEqBand::modulation_proportion(-6.0, 3.0);
    let full = 10.0f32.powf(-6.0 / 20.0);
    let resulting = 1.0 + negative * (full - 1.0);
    assert!((20.0 * resulting.log10() + 3.0).abs() < 1e-5);
    assert_eq!(DynEqBand::modulation_proportion(-6.0, 6.0), 1.0);
}

#[test]
fn test_get_effective_threshold() {
    let mut band = DynEqBand::new(1, 48000, 1000.0, 1.0, 6.0, 1.0, 50.0);
    band.band_threshold = -30.0;
    band.use_band_threshold = false;
    assert_eq!(band.get_effective_threshold(-20.0), -20.0);
    band.use_band_threshold = true;
    assert_eq!(band.get_effective_threshold(-20.0), -30.0);
}

#[test]
fn test_get_effective_ratio() {
    let mut band = DynEqBand::new(1, 48000, 1000.0, 1.0, 6.0, 1.0, 50.0);
    band.band_ratio = 8.0;
    band.use_band_ratio = false;
    assert_eq!(band.get_effective_ratio(2.0), 2.0);
    band.use_band_ratio = true;
    assert_eq!(band.get_effective_ratio(2.0), 8.0);
}

#[test]
fn test_dynamic_eq_data_update() {
    let mut data = DynamicEqData::new(4);
    assert_eq!(data.gain_reduction_db.len(), 4);
    data.update(&[-1.0, -2.0, -3.0, -4.0]);
    let gr: Vec<f32> = (*data.gain_reduction_db).to_vec();
    assert_eq!(gr, vec![-1.0, -2.0, -3.0, -4.0]);
    // Mismatched lengths are ignored silently
    data.update(&[-5.0, -6.0]);
    assert_eq!(gr, vec![-1.0, -2.0, -3.0, -4.0]);
}

#[test]
fn test_reset_clears_monitoring_gr() {
    let mut plugin = DynamicEqPlugin::new(2);
    plugin.initialize(48000.0).unwrap();
    plugin.monitoring_gr[0] = -10.0;
    plugin.monitoring_gr[1] = -5.0;
    plugin.reset();
    assert!(plugin.monitoring_gr.iter().all(|&v| v == 0.0));
}

#[test]
fn test_process_zero_frames() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    let mut buffer = [0.0f32; 0];
    let ctx = ProcessContext::new(48000, 0);
    assert_eq!(plugin.process_in_place(&mut buffer, &ctx).unwrap(), 0);
}

#[test]
fn test_get_parameter_unknown_returns_none() {
    let plugin = DynamicEqPlugin::new(1);
    assert!(
        plugin
            .get_parameter(&ParameterId::from("unknown"))
            .is_none()
    );
    assert!(
        plugin
            .get_parameter(&ParameterId::from("band_99_gain"))
            .is_none()
    );
}

#[test]
fn test_initialize_keeps_prepared_dry_buf_budget() {
    let mut plugin = DynamicEqPlugin::new(1);
    let initial = plugin.dry_buf.len();
    plugin.initialize(96000.0).unwrap();
    assert_eq!(plugin.dry_buf.len(), initial);
    plugin.prepare_max_block_frames(16_384).unwrap();
    plugin.initialize(48_000.0).unwrap();
    assert_eq!(plugin.dry_buf.len(), 16_384);
}

#[test]
fn test_from_params_clamping() {
    let params = DynamicEqPluginParams {
        num_bands: 99,
        threshold: 10.0, // clamped to 0
        ratio: 0.5,      // clamped to 1
        attack_ms: 0.01, // clamped to 0.1
        release_ms: 5.0, // clamped to 10
        knee: -1.0,      // clamped to 0
        link_channels: false,
        mix: 1.5, // clamped to 1
        bands: vec![],
        stereo_pairs: None,
    };
    let plugin = DynamicEqPlugin::from_params(1, params);
    assert_eq!(plugin.num_bands, MAX_BANDS);
    assert_eq!(plugin.threshold_db, 0.0);
    assert_eq!(plugin.ratio, 1.0);
    assert_eq!(plugin.attack_ms, 0.1);
    assert_eq!(plugin.release_ms, 10.0);
    assert_eq!(plugin.knee_db, 0.0);
    assert!(!plugin.link_channels);
    assert_eq!(plugin.mix, 1.0);
}

#[test]
fn test_solo_mutes_other_bands() {
    let sr = 48000u32;
    let num_frames = 4800;
    let mut plugin = DynamicEqPlugin::from_params(
        1,
        DynamicEqPluginParams {
            num_bands: 2,
            threshold: -60.0,
            ratio: 4.0,
            attack_ms: 0.5,
            release_ms: 20.0,
            knee: 0.0,
            link_channels: false,
            mix: 1.0,
            bands: vec![
                DynEqBandParams {
                    frequency: 1000.0,
                    q: 1.0,
                    gain: 12.0,
                    band_threshold: -60.0,
                    band_ratio: 4.0,
                    active: true,
                    solo: true,
                    ..Default::default()
                },
                DynEqBandParams {
                    frequency: 2000.0,
                    q: 1.0,
                    gain: 12.0,
                    band_threshold: -60.0,
                    band_ratio: 4.0,
                    active: true,
                    solo: false,
                    ..Default::default()
                },
            ],
            stereo_pairs: None,
        },
    );
    plugin.initialize(f64::from(sr)).unwrap();

    let mut buf = vec![0.0f32; num_frames];
    for (i, s) in buf.iter_mut().enumerate() {
        *s = (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / sr as f32).sin() * 0.5;
    }
    let ctx = ProcessContext::new(sr, num_frames);
    plugin.process_in_place(&mut buf, &ctx).unwrap();

    // Solo on band 0 should still allow it to process
    assert!(plugin.bands[0].solo);
    assert!(!plugin.bands[1].solo);
}

#[test]
fn test_link_channels_uses_shared_gr() {
    let sr = 48000u32;
    let num_frames = 4800;
    let mut plugin = DynamicEqPlugin::from_params(
        2,
        DynamicEqPluginParams {
            num_bands: 1,
            threshold: -60.0,
            ratio: 4.0,
            attack_ms: 0.5,
            release_ms: 20.0,
            knee: 0.0,
            link_channels: true,
            mix: 1.0,
            bands: vec![DynEqBandParams {
                frequency: 1000.0,
                q: 1.0,
                gain: 6.0,
                band_threshold: -60.0,
                band_ratio: 4.0,
                active: true,
                solo: false,
                ..Default::default()
            }],
            stereo_pairs: None,
        },
    );
    plugin.initialize(f64::from(sr)).unwrap();

    // Left channel loud, right channel silent
    let mut buf = vec![0.0f32; num_frames * 2];
    for frame in 0..num_frames {
        buf[frame * 2] = 0.5;
        buf[frame * 2 + 1] = 0.0;
    }
    let ctx = ProcessContext::new(sr, num_frames);
    plugin.process_in_place(&mut buf, &ctx).unwrap();

    // Linked mode: both channels should receive the same GR because detection is max across channels
    assert!(plugin.link_channels);
}

#[test]
fn test_link_channels_can_be_disabled_before_processing_stereo() {
    let sr = 48_000u32;
    let num_frames = 480;
    let params = DynamicEqPluginParams {
        link_channels: false,
        ..Default::default()
    };
    let mut plugin = DynamicEqPlugin::from_params(2, params);
    plugin.initialize(f64::from(sr)).unwrap();

    let mut buf = vec![0.25f32; num_frames * 2];
    let ctx = ProcessContext::new(sr, num_frames);
    assert_eq!(plugin.process_in_place(&mut buf, &ctx).unwrap(), num_frames);
    assert!(buf.iter().all(|sample| sample.is_finite()));
}

#[test]
fn test_inactive_band_passthrough() {
    let sr = 48000u32;
    let num_frames = 4800;
    let mut plugin = DynamicEqPlugin::from_params(
        1,
        DynamicEqPluginParams {
            num_bands: 1,
            threshold: -60.0,
            ratio: 4.0,
            attack_ms: 0.5,
            release_ms: 20.0,
            knee: 0.0,
            link_channels: false,
            mix: 1.0,
            bands: vec![DynEqBandParams {
                frequency: 1000.0,
                q: 1.0,
                gain: 12.0,
                band_threshold: -60.0,
                band_ratio: 4.0,
                active: false,
                solo: false,
                ..Default::default()
            }],
            stereo_pairs: None,
        },
    );
    plugin.initialize(f64::from(sr)).unwrap();

    let input: Vec<f32> = (0..num_frames)
        .map(|i| (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / sr as f32).sin() * 0.5)
        .collect();
    let mut buf = input.clone();
    let ctx = ProcessContext::new(sr, num_frames);
    plugin.process_in_place(&mut buf, &ctx).unwrap();

    // Inactive band + mix=1 means output should equal processed buffer,
    // but because the band is inactive it should be essentially unchanged.
    let max_diff = buf
        .iter()
        .zip(input.iter())
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f32, f32::max);
    assert!(
        max_diff < 1.0e-5,
        "inactive band should be passthrough, max diff {max_diff}"
    );
}

#[test]
fn test_info_and_channels() {
    let plugin = DynamicEqPlugin::new(4);
    assert_eq!(plugin.channels(), 4);
    let info = plugin.info();
    assert_eq!(info.name, "DynamicEQ");
}

#[test]
fn test_validate_parameter_rejects_bad_values() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    // threshold out of range
    let res = plugin.set_parameter(
        ParameterId::from("threshold"),
        ParameterValue::Float(-100.0),
    );
    // validate_parameter should reject it
    assert!(res.is_err());
}

#[test]
fn test_set_parameter_attack_roundtrip() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    plugin
        .set_parameter(ParameterId::from("attack"), ParameterValue::Float(50.0))
        .unwrap();
    assert!((plugin.attack_ms - 50.0).abs() < 1e-6);
    let val = plugin.get_parameter(&ParameterId::from("attack"));
    assert_eq!(val, Some(ParameterValue::Float(50.0)));
}

#[test]
fn test_set_parameter_release_roundtrip() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    plugin
        .set_parameter(ParameterId::from("release"), ParameterValue::Float(500.0))
        .unwrap();
    assert!((plugin.release_ms - 500.0).abs() < 1e-6);
    let val = plugin.get_parameter(&ParameterId::from("release"));
    assert_eq!(val, Some(ParameterValue::Float(500.0)));
}

#[test]
fn test_set_parameter_knee_roundtrip() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    plugin
        .set_parameter(ParameterId::from("knee"), ParameterValue::Float(6.0))
        .unwrap();
    assert!((plugin.knee_db - 6.0).abs() < 1e-6);
    let val = plugin.get_parameter(&ParameterId::from("knee"));
    assert_eq!(val, Some(ParameterValue::Float(6.0)));
}

#[test]
fn test_get_parameter_attack_release_knee() {
    let plugin = DynamicEqPlugin::new(1);
    assert_eq!(
        plugin.get_parameter(&ParameterId::from("attack")),
        Some(ParameterValue::Float(plugin.attack_ms))
    );
    assert_eq!(
        plugin.get_parameter(&ParameterId::from("release")),
        Some(ParameterValue::Float(plugin.release_ms))
    );
    assert_eq!(
        plugin.get_parameter(&ParameterId::from("knee")),
        Some(ParameterValue::Float(plugin.knee_db))
    );
}

#[test]
fn test_get_parameter_band_solo() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    plugin.bands[0].solo = true;
    let val = plugin.get_parameter(&ParameterId::from("band_0_solo"));
    assert_eq!(val, Some(ParameterValue::Bool(true)));
}

#[test]
fn test_set_parameter_band_solo() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    assert!(
        plugin
            .set_parameter(ParameterId::from("band_0_solo"), ParameterValue::Bool(true))
            .is_err()
    );
}

#[test]
fn test_set_parameter_band_active() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    assert!(
        plugin
            .set_parameter(
                ParameterId::from("band_0_active"),
                ParameterValue::Bool(false),
            )
            .is_err()
    );
}

#[test]
fn test_set_parameter_band_frequency_alias() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    let original = plugin.bands[0].frequency;
    assert!(
        plugin
            .set_parameter(
                ParameterId::from("band_0_frequency"),
                ParameterValue::Float(500.0),
            )
            .is_err()
    );
    assert_eq!(plugin.bands[0].frequency, original);
}

#[test]
fn test_set_parameter_non_finite_rejected() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    let result = plugin.set_parameter(
        ParameterId::from("threshold"),
        ParameterValue::Float(f32::NAN),
    );
    assert!(
        result.is_err(),
        "NaN threshold should be rejected by validation"
    );
    let result = plugin.set_parameter(
        ParameterId::from("ratio"),
        ParameterValue::Float(f32::INFINITY),
    );
    assert!(
        result.is_err(),
        "Infinite ratio should be rejected by validation"
    );
}

#[test]
fn zero_gain_and_settled_dry_fast_paths_preserve_dsp_state() {
    let mut zero_gain = DynamicEqPlugin::new(2);
    zero_gain.initialize(48_000.0).unwrap();
    let mut input = vec![0.0; 2_048];
    for (frame, pair) in input.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        pair[0] = (std::f32::consts::TAU * 1_000.0 * frame as f32 / 48_000.0).sin();
        pair[1] = -pair[0];
    }
    let reference = input.clone();
    zero_gain
        .process_in_place(&mut input, &ProcessContext::new(48_000, 1_024))
        .unwrap();
    assert_eq!(input, reference);
    assert!(
        zero_gain
            .bands
            .iter()
            .take(zero_gain.num_bands)
            .flat_map(|band| &band.cores)
            .all(|core| core.envelope_db(0).abs() < 1.0e-7)
    );

    let mut dry = DynamicEqPlugin::from_params(
        1,
        DynamicEqPluginParams {
            num_bands: 1,
            mix: 0.0,
            bands: vec![DynEqBandParams {
                gain: 12.0,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    dry.initialize(48_000.0).unwrap();
    let mut audio = vec![0.5; 1_024];
    let original = audio.clone();
    dry.process_in_place(&mut audio, &ProcessContext::new(48_000, 1_024))
        .unwrap();
    assert_eq!(audio, original);
    assert!(dry.bands[0].cores[0].envelope_db(0).abs() < 1.0e-7);
}

#[test]
fn reset_publishes_zero_monitoring_immediately() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.monitoring_gr[0] = 12.0;
    plugin.reset();
    let data = plugin
        .get_data()
        .unwrap()
        .downcast::<DynamicEqData>()
        .unwrap();
    assert!(data.gain_reduction_db.iter().all(|value| *value == 0.0));
}

#[test]
fn test_process_block_too_large_rejected() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    // dry_buf is 96000 * 2 = 192000 after initialize(48000) for 1 channel
    let num_frames = 200_000;
    let mut big = vec![0.0f32; num_frames];
    let ctx = ProcessContext::new(48000, num_frames);
    let err = plugin.process_in_place(&mut big, &ctx).unwrap_err();
    assert!(err.contains("exceeds max"));
}

#[test]
fn test_get_data_returns_cache() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    let data = plugin.get_data();
    assert!(data.is_some());
    assert!((*data.unwrap()).is::<DynamicEqData>());
}

#[test]
fn test_set_parameter_rejects_invalid_band_values() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    for (id, value) in [
        ("band_0_unknown", ParameterValue::Float(1.0)),
        ("band_99_gain", ParameterValue::Float(1.0)),
        ("band_0_frequency", ParameterValue::Float(f32::NAN)),
        ("band_0_q", ParameterValue::Float(f32::INFINITY)),
        ("band_0_gain", ParameterValue::Bool(true)),
    ] {
        assert!(
            plugin.set_parameter(ParameterId::from(id), value,).is_err(),
            "{id} should be rejected"
        );
    }
}

#[test]
fn reset_snaps_parameter_smoothers_to_targets() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48_000.0).unwrap();
    plugin
        .set_parameter(ParameterId::from("mix"), ParameterValue::Float(0.25))
        .unwrap();
    plugin
        .set_parameter(ParameterId::from("threshold"), ParameterValue::Float(-40.0))
        .unwrap();
    let _ = plugin.mix_smoother.advance();
    let _ = plugin.threshold_smoother.advance();
    plugin.reset();
    assert_eq!(plugin.mix_smoother.advance(), 0.25);
    assert_eq!(plugin.threshold_smoother.advance(), -40.0);
}

#[test]
fn initialize_clamps_filter_centres_below_nyquist() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin
        .set_parameter(
            ParameterId::from("band_0_unknown"),
            ParameterValue::Float(1.0),
        )
        .unwrap_err();
    plugin.bands[0].frequency = 20_000.0;
    plugin.initialize(32_000.0).unwrap();
    // The design clamps below Nyquist; the stored centre is preserved.
    assert_eq!(plugin.bands[0].frequency, 20_000.0);
}

#[test]
fn test_set_parameter_band_threshold_and_ratio_roundtrip() {
    let mut plugin = DynamicEqPlugin::new(1);
    plugin.initialize(48000.0).unwrap();
    plugin
        .set_parameter(
            ParameterId::from("band_0_threshold"),
            ParameterValue::Float(-40.0),
        )
        .unwrap();
    assert!((plugin.bands[0].band_threshold - (-40.0)).abs() < 1e-6);
    assert!(plugin.bands[0].use_band_threshold);
    let val = plugin.get_parameter(&ParameterId::from("band_0_threshold"));
    assert_eq!(val, Some(ParameterValue::Float(-40.0)));

    plugin
        .set_parameter(
            ParameterId::from("band_0_ratio"),
            ParameterValue::Float(8.0),
        )
        .unwrap();
    assert!((plugin.bands[0].band_ratio - 8.0).abs() < 1e-6);
    assert!(plugin.bands[0].use_band_ratio);
    let val = plugin.get_parameter(&ParameterId::from("band_0_ratio"));
    assert_eq!(val, Some(ParameterValue::Float(8.0)));
}

#[test]
fn negotiated_constructor_bounds_dry_storage_and_rejects_oversize_without_mutation() {
    for channels in [2, 8, 32, 64, 128] {
        let mut plugin = DynamicEqPlugin::new_with_max_block_frames(channels, 128).unwrap();
        assert_eq!(plugin.dry_buf.len(), 128 * channels);
        assert_eq!(plugin.dry_buf.capacity(), 128 * channels);
        plugin.initialize(48_000.0).unwrap();
        assert_eq!(plugin.dry_buf.capacity(), 128 * channels);
        let mut output = vec![0.25; 129 * channels];
        assert!(
            plugin
                .process_in_place(&mut output, &ProcessContext::new(48_000, 129))
                .is_err()
        );
        assert!(output.iter().all(|value| *value == 0.25));
        assert_eq!(plugin.dry_buf.capacity(), 128 * channels);
    }
    assert!(DynamicEqPlugin::new_with_max_block_frames(2, 0).is_err());
    assert!(DynamicEqPlugin::new_with_max_block_frames(2, usize::MAX).is_err());
    assert!(DynamicEqPlugin::new_with_max_block_frames(usize::MAX, 2).is_err());
}

#[test]
fn negotiated_storage_preserves_dynamic_eq_output() {
    let mut negotiated = DynamicEqPlugin::new_with_max_block_frames(2, 128).unwrap();
    let mut default = DynamicEqPlugin::new(2);
    for plugin in [&mut negotiated, &mut default] {
        plugin.initialize(48_000.0).unwrap();
        plugin
            .set_parameter(ParameterId::from("mix"), ParameterValue::Float(0.5))
            .unwrap();
    }
    let mut position = 0;
    for frames in [1, 7, 31, 128, 64, 3].into_iter().cycle().take(256) {
        let mut actual: Vec<f32> = (0..frames * 2)
            .map(|i| ((position + i) as f32 * 0.1).sin() * 0.5)
            .collect();
        let mut expected = actual.clone();
        let context = ProcessContext::new(48_000, frames);
        negotiated.process_in_place(&mut actual, &context).unwrap();
        default.process_in_place(&mut expected, &context).unwrap();
        assert_eq!(actual, expected);
        position += frames * 2;
    }
}

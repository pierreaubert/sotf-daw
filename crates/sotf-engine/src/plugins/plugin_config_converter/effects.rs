//! Converters for effect, utility, and monitoring plugins.

use super::PluginConfig;
use crate::plugins::PluginSettings;
use serde_json::json;

pub fn convert_dither(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::Dither {
        bit_depth,
        noise_shaping,
        dither_type,
        seed,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "dither",
        json!({
            "bit_depth": bit_depth,
            "noise_shaping": noise_shaping,
            "dither_type": dither_type,
            "seed": seed,
        }),
    ))
}

pub fn convert_aec(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::Aec {
        echo_tail_ms,
        step_size,
        post_filter_enabled,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "aec",
        json!({
            "echo_tail_ms": *echo_tail_ms as f32,
            "step_size": *step_size as f32,
            "post_filter_enabled": post_filter_enabled,
        }),
    ))
}

pub fn convert_stereo_imager(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::StereoImager {
        width,
        low_mid_freq,
        mid_high_freq,
        low_width,
        mid_width,
        high_width,
        mono_bass,
        mix,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "stereo_imager",
        json!({
            "width": *width as f32,
            "low_mid_freq": *low_mid_freq as f32,
            "mid_high_freq": *mid_high_freq as f32,
            "low_width": *low_width as f32,
            "mid_width": *mid_width as f32,
            "high_width": *high_width as f32,
            "mono_bass": mono_bass,
            "mix": *mix as f32,
        }),
    ))
}

pub fn convert_saturation(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::Saturation {
        mode,
        drive,
        tone,
        exciter_freq,
        oversampling,
        output_gain_db,
        mix,
        dynamic_amount,
        dynamic_attack_ms,
        dynamic_release_ms,
        dc_blocker,
        use_adaa,
    } = settings
    else {
        return None;
    };
    let mode_str = sotf_plugins::param_specs::saturation::MODES
        .get(*mode as usize)
        .unwrap_or(&"Soft Clip");
    let os_str = sotf_plugins::param_specs::saturation::OVERSAMPLING_OPTIONS
        .get(*oversampling as usize)
        .unwrap_or(&"Off");
    Some(PluginConfig::new(
        "saturation",
        json!({
            "mode": mode_str,
            "drive": *drive as f32,
            "tone": *tone as f32,
            "exciter_freq": *exciter_freq as f32,
            "oversampling": os_str,
            "output_gain_db": *output_gain_db as f32,
            "mix": *mix as f32,
            "dynamic_amount": *dynamic_amount as f32,
            "dynamic_attack_ms": *dynamic_attack_ms as f32,
            "dynamic_release_ms": *dynamic_release_ms as f32,
            "dc_blocker_enabled": dc_blocker,
            "use_adaa": use_adaa,
        }),
    ))
}

fn analog_model_name(index: f64) -> &'static str {
    sotf_plugins::plugin_analog_common::MODEL_NAMES
        .get(index as usize)
        .copied()
        .unwrap_or("Harmonics")
}

pub fn convert_analog_eq(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::AnalogEq {
        low_freq,
        low_gain,
        mid1_freq,
        mid1_gain,
        mid1_q,
        mid2_freq,
        mid2_gain,
        mid2_q,
        high_freq,
        high_gain,
        analog_model,
        analog_drive,
        analog_color,
        analog_character,
        analog_trim,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "analog_eq",
        json!({
            "low_freq": *low_freq,
            "low_gain": *low_gain,
            "mid1_freq": *mid1_freq,
            "mid1_gain": *mid1_gain,
            "mid1_q": *mid1_q,
            "mid2_freq": *mid2_freq,
            "mid2_gain": *mid2_gain,
            "mid2_q": *mid2_q,
            "high_freq": *high_freq,
            "high_gain": *high_gain,
            "analog_model": analog_model_name(*analog_model),
            "analog_drive": *analog_drive,
            "analog_color": *analog_color,
            "analog_character": *analog_character,
            "analog_trim": *analog_trim,
        }),
    ))
}

pub fn convert_analog_limiter(
    settings: &PluginSettings,
    _sample_rate: f64,
) -> Option<PluginConfig> {
    let PluginSettings::AnalogLimiter {
        threshold,
        release,
        lookahead,
        soft,
        true_peak,
        mix,
        analog_model,
        analog_drive,
        analog_color,
        analog_character,
        analog_trim,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "analog_limiter",
        json!({
            "threshold": *threshold,
            "release": *release,
            "lookahead": *lookahead,
            "soft": *soft,
            "true_peak": *true_peak,
            "mix": *mix,
            "analog_model": analog_model_name(*analog_model),
            "analog_drive": *analog_drive,
            "analog_color": *analog_color,
            "analog_character": *analog_character,
            "analog_trim": *analog_trim,
        }),
    ))
}

pub fn convert_analog_compressor(
    settings: &PluginSettings,
    _sample_rate: f64,
) -> Option<PluginConfig> {
    let PluginSettings::AnalogCompressor {
        threshold,
        ratio,
        attack,
        release,
        knee,
        makeup,
        mix,
        auto_makeup,
        analog_model,
        analog_drive,
        analog_color,
        analog_character,
        analog_trim,
        range_db,
        hold_ms,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "analog_compressor",
        json!({
            "threshold": *threshold,
            "ratio": *ratio,
            "attack": *attack,
            "release": *release,
            "knee": *knee,
            "makeup": *makeup,
            "mix": *mix,
            "auto_makeup": *auto_makeup,
            "analog_model": analog_model_name(*analog_model),
            "analog_drive": *analog_drive,
            "analog_color": *analog_color,
            "analog_character": *analog_character,
            "analog_trim": *analog_trim,
            "range_db": *range_db,
            "hold_ms": *hold_ms,
        }),
    ))
}

pub fn convert_loudness_compensation(
    settings: &PluginSettings,
    _sample_rate: f64,
) -> Option<PluginConfig> {
    let PluginSettings::LoudnessCompensation {
        low_freq,
        low_gain,
        high_freq,
        high_gain,
        mid_enabled,
        mid_freq,
        mid_gain,
        mid_q,
        auto_gain_enabled,
        auto_gain_max_db,
        auto_gain_smoothing_ms,
        mode,
        playback_level_db,
        reference_level_db,
        playback_volume_db,
        auto_gain_position,
        headroom_normalized,
        auto_calibrated,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "loudness_compensation",
        json!({
            "low_freq": low_freq,
            "low_gain": low_gain,
            "high_freq": high_freq,
            "high_gain": high_gain,
            "mid_enabled": mid_enabled,
            "mid_freq": mid_freq,
            "mid_gain": mid_gain,
            "mid_q": mid_q,
            "auto_gain_enabled": auto_gain_enabled,
            "auto_gain_max_db": auto_gain_max_db,
            "auto_gain_smoothing_ms": auto_gain_smoothing_ms,
            "mode": mode,
            "playback_level_db": playback_level_db,
            "reference_level_db": reference_level_db,
            "playback_volume_db": playback_volume_db,
            "auto_gain_position": match auto_gain_position { 1 => "pre", 2 => "post", _ => "disabled" },
            "headroom_normalized": headroom_normalized,
            "auto_calibrated": auto_calibrated,
        }),
    ))
}

pub fn convert_fletcher_munson(
    settings: &PluginSettings,
    _sample_rate: f64,
) -> Option<PluginConfig> {
    let current = settings.legacy_fletcher_munson_settings()?;
    convert_loudness_compensation(&current, _sample_rate)
}

pub fn convert_convolution(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::Convolution {
        ir_file,
        mix,
        gain_db,
        use_nupc,
        zero_latency_head,
        head_taps,
        true_stereo,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "convolution",
        json!({
            "ir_file": ir_file,
            "mix": mix,
            "gain_db": gain_db,
            "use_nupc": use_nupc,
            "zero_latency_head": zero_latency_head,
            "head_taps": head_taps,
            "true_stereo": true_stereo,
        }),
    ))
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "registered as a PluginConfigConverter, whose fn signature returns Option<PluginConfig>"
)]
pub fn convert_loudness_monitor(
    _settings: &PluginSettings,
    _sample_rate: f64,
) -> Option<PluginConfig> {
    Some(PluginConfig::new("loudness_monitor", json!({})))
}

pub fn convert_spectrum_analyzer(
    settings: &PluginSettings,
    _sample_rate: f64,
) -> Option<PluginConfig> {
    let PluginSettings::SpectrumAnalyzer {
        num_bins,
        min_freq,
        max_freq,
        smoothing,
        tilt_correction,
        tilt_reference,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "spectrum_analyzer",
        json!({
            "num_bins": num_bins,
            "min_freq": min_freq,
            "max_freq": max_freq,
            "smoothing": smoothing,
            "tilt_correction": tilt_correction,
            "tilt_reference": tilt_reference,
        }),
    ))
}

pub fn convert_channel_mute_solo(
    settings: &PluginSettings,
    _sample_rate: f64,
) -> Option<PluginConfig> {
    let PluginSettings::ChannelMuteSolo {
        enabled,
        dim_gain_db,
        fade_ms,
        channel_states,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "channel_mute_solo",
        json!({
            "enabled": enabled,
            "dim_gain_db": dim_gain_db,
            "fade_ms": fade_ms,
            "channel_states": channel_states,
        }),
    ))
}

pub fn convert_matrix(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::Matrix {
        input_channels,
        output_channels,
        matrix,
        channel_states,
    } = settings
    else {
        return None;
    };
    let off_diag_count = matrix
        .iter()
        .enumerate()
        .filter(|(idx, v)| {
            let row = idx / input_channels;
            let col = idx % input_channels;
            row != col && v.abs() > 1e-6
        })
        .count();
    if off_diag_count > 0 {
        let off_diag_entries: Vec<_> = matrix
            .iter()
            .enumerate()
            .filter(|(idx, v)| {
                let row = idx / input_channels;
                let col = idx % input_channels;
                row != col && v.abs() > 1e-6
            })
            .map(|(idx, v)| {
                let row = idx / input_channels;
                let col = idx % input_channels;
                format!("in{col}→out{row}={v:.3}")
            })
            .collect();
        log::debug!(
            "[Matrix::to_plugin_config] {}x{} with {} off-diagonal: [{}]",
            input_channels,
            output_channels,
            off_diag_count,
            off_diag_entries.join(", "),
        );
    }
    Some(PluginConfig::new(
        "matrix",
        json!({
            "input_channels": input_channels,
            "output_channels": output_channels,
            "matrix": matrix,
            "channel_states": channel_states,
        }),
    ))
}

pub fn convert_denoiser(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::Denoiser {
        reduction_db,
        floor_db,
        smoothing,
        attack_ms,
        release_ms,
        low_latency,
        polyphonic_detection,
        mcra_alpha_s,
        mcra_alpha_p,
        mcra_l,
        mcra_delta,
        transparency,
        dd_enabled,
        dd_alpha,
        psychoacoustic_masking,
        spectral_smoothing_enabled,
        temporal_smoothing_enabled,
        spectral_sub_enabled,
        spectral_sub_alpha,
        spectral_sub_beta,
        learn_noise,
        use_captured_profile,
        clear_profile,
        formant_preservation,
        formant_strength,
        multi_resolution,
        harmonic_percussive,
        spatial_denoise,
        spatial_strength,
        curve_low,
        curve_mid,
        curve_high,
        audition_residual,
    } = settings
    else {
        return None;
    };
    Some(PluginConfig::new(
        "denoiser",
        json!({
            "reduction_db": reduction_db,
            "floor_db": floor_db,
            "smoothing": smoothing,
            "attack_ms": attack_ms,
            "release_ms": release_ms,
            "low_latency": low_latency,
            "polyphonic_detection": polyphonic_detection,
            "mcra_alpha_s": mcra_alpha_s,
            "mcra_alpha_p": mcra_alpha_p,
            "mcra_l": mcra_l,
            "mcra_delta": mcra_delta,
            "transparency": transparency,
            "dd_enabled": dd_enabled,
            "dd_alpha": dd_alpha,
            "psychoacoustic_masking": psychoacoustic_masking,
            "spectral_smoothing_enabled": spectral_smoothing_enabled,
            "temporal_smoothing_enabled": temporal_smoothing_enabled,
            "spectral_sub_enabled": spectral_sub_enabled,
            "spectral_sub_alpha": spectral_sub_alpha,
            "spectral_sub_beta": spectral_sub_beta,
            "learn_noise": learn_noise,
            "use_captured_profile": use_captured_profile,
            "clear_profile": clear_profile,
            "formant_preservation": formant_preservation,
            "formant_strength": formant_strength,
            "multi_resolution": multi_resolution,
            "harmonic_percussive": harmonic_percussive,
            "spatial_denoise": spatial_denoise,
            "spatial_strength": spatial_strength,
            "curve_low": curve_low,
            "curve_mid": curve_mid,
            "curve_high": curve_high,
            "audition_residual": audition_residual,
        }),
    ))
}

pub fn convert_declick(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::Declick {
        enabled,
        sensitivity,
        link_channels,
        mode,
        bands,
        crossover_hz,
        frequency_skew,
        repair_width,
        audition_residual,
    } = settings
    else {
        return None;
    };
    // The factory/DSP/PARAMS key is `audition_residual` (not `audition`);
    // emitting the exact key keeps the monitor control audible end to end.
    Some(PluginConfig::new(
        "declick",
        json!({
        "enabled": enabled,
        "sensitivity": sensitivity,
        "link_channels": link_channels,
        "mode": mode,
        "bands": bands,
        "crossover_hz": crossover_hz,
        "frequency_skew": frequency_skew,
        "repair_width": repair_width,
        "audition_residual": audition_residual,
        }),
    ))
}

pub fn convert_hiss_reducer(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::HissReducer {
        enabled,
        threshold_db,
        frequency_hz,
        strength,
        spectral_mode,
        learn_noise: _,
        use_captured_profile,
        clear_profile: _,
        curve_low,
        curve_mid,
        curve_high,
        link_mode,
        transient_guard,
        captured_profile,
    } = settings
    else {
        return None;
    };
    // `learn_noise`/`clear_profile` are momentary control-thread capture
    // actions, not restorable state: the hiss factory struct denies unknown
    // fields and has no trigger keys, so they must not appear in construction
    // JSON (unlike the lenient denoiser factory, which silently ignores them).
    // A preset with `learn_noise=true` reloads as a no-op for construction;
    // the restoration owner owns the capture-action path.
    // A carried `captured_profile` blob is forwarded verbatim into the
    // existing factory params; `None` omits the key so legacy settings
    // convert exactly as before. Malformed blobs fail factory construction
    // transactionally via `NoiseProfileData::validate`.
    let mut parameters = json!({
        "enabled": enabled,
        "threshold_db": threshold_db,
        "frequency_hz": frequency_hz,
        "strength": strength,
        "spectral_mode": spectral_mode,
        "use_captured_profile": use_captured_profile,
        "curve_low": curve_low,
        "curve_mid": curve_mid,
        "curve_high": curve_high,
        "link_mode": link_mode,
        "transient_guard": transient_guard,
    });
    if let Some(profile) = captured_profile {
        parameters["captured_profile"] = json!(profile);
    }
    Some(PluginConfig::new("hiss_reducer", parameters))
}

pub fn convert_speech_denoiser(
    settings: &PluginSettings,
    _sample_rate: f64,
) -> Option<PluginConfig> {
    let PluginSettings::SpeechDenoiser {
        deep_filter,
        enabled,
        strength,
        model,
    } = settings
    else {
        return None;
    };
    let mut parameters = json!({
        "enabled": enabled,
        "strength": strength,
        "model": model,
    });
    if let Some(config) = deep_filter {
        parameters["deep_filter"] = serde_json::to_value(config).ok()?;
    }
    Some(PluginConfig::new("speech_denoiser", parameters))
}

pub fn convert_pnd(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::Pnd {
        neural_pitch,
        correction_strength,
        analysis_window_ms,
        drift_smoothing,
        multi_channel_analysis,
        confidence_threshold,
        reference_frequency_hz,
        formant_preservation,
        formant_strength,
        phase_vocoder: _,
    } = settings
    else {
        return None;
    };
    let mut parameters = json!({
        "correction_strength": correction_strength,
        "analysis_window_ms": analysis_window_ms,
        "drift_smoothing": drift_smoothing,
        "multi_channel_analysis": multi_channel_analysis,
        "confidence_threshold": confidence_threshold,
        "reference_frequency_hz": reference_frequency_hz,
        "formant_preservation": formant_preservation,
        "formant_strength": formant_strength,
    });
    if let Some(neural) = neural_pitch {
        parameters["neural_pitch"] = serde_json::to_value(neural).ok()?;
    }
    Some(PluginConfig::new("pnd", parameters))
}

pub fn convert_ab_compare(settings: &PluginSettings, _sample_rate: f64) -> Option<PluginConfig> {
    let PluginSettings::ABCompare {
        mix,
        mix_mode,
        selected_path,
        bypass,
        auto_gain_enabled,
        loudness_type,
        max_auto_gain_db,
        gain_smoothing_ms,
        mix_transition_ms,
        path_a_config,
        path_b_config,
        phase_invert_a,
        phase_invert_b,
        difference_mode,
        band_mask_low_hz,
        band_mask_high_hz,
        ..
    } = settings
    else {
        return None;
    };
    let loudness_type_str = match loudness_type {
        0 => "Momentary",
        _ => "ShortTerm",
    };
    let mix_mode_str = match mix_mode {
        0 => "Potentiometer",
        _ => "Binary",
    };
    let path_a_val: serde_json::Value =
        serde_json::from_str(path_a_config).unwrap_or(json!({"type": "None"}));
    let path_b_val: serde_json::Value =
        serde_json::from_str(path_b_config).unwrap_or(json!({"type": "None"}));
    Some(PluginConfig::new(
        "ab_compare",
        json!({
            "mix": mix,
            "mix_mode": mix_mode_str,
            "selected_path": selected_path,
            "bypass": bypass,
            "auto_gain_enabled": auto_gain_enabled,
            "loudness_type": loudness_type_str,
            "max_auto_gain_db": max_auto_gain_db,
            "gain_smoothing_ms": gain_smoothing_ms,
            "mix_transition_ms": mix_transition_ms,
            "path_a": path_a_val,
            "path_b": path_b_val,
            "phase_invert_a": phase_invert_a,
            "phase_invert_b": phase_invert_b,
            "difference_mode": difference_mode,
            "band_mask_low_hz": band_mask_low_hz,
            "band_mask_high_hz": band_mask_high_hz,
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::plugin_type::PluginType;

    #[test]
    fn speech_backend_policy_survives_serialization_and_engine_conversion() {
        let mut settings = PluginSettings::default_for(&PluginType::SpeechDenoiser).unwrap();
        let legacy = convert_speech_denoiser(&settings, 48_000.0).unwrap();
        assert!(legacy.parameters.get("deep_filter").is_none());
        let policy = json!({
            "model_path": "models/DeepFilterNet2_onnx.tar.gz",
            "sha256": "412e81d8d1779b8f925ac4b53472655a9f866c4af73dbf930ab587359f631628",
            "playout_packets": 8
        });
        let PluginSettings::SpeechDenoiser { deep_filter, .. } = &mut settings else {
            unreachable!()
        };
        *deep_filter = Some(serde_json::from_value(policy.clone()).unwrap());
        let saved = serde_json::to_value(&settings).unwrap();
        let restored: PluginSettings = serde_json::from_value(saved).unwrap();
        let config = convert_speech_denoiser(&restored, 96_000.0).unwrap();
        assert_eq!(config.parameters["deep_filter"], policy);
        assert_eq!(config.parameters["model"], legacy.parameters["model"]);
        assert_eq!(config.parameters["strength"], legacy.parameters["strength"]);
    }

    #[test]
    fn dither_defaults_and_values_reach_engine_config() {
        let defaults = PluginSettings::default_for(&PluginType::Dither).unwrap();
        let default_config = convert_dither(&defaults, 48_000.0).unwrap();
        assert_eq!(default_config.plugin_type, "dither");
        assert_eq!(default_config.parameters["bit_depth"], 0);
        assert_eq!(default_config.parameters["noise_shaping"], true);
        assert_eq!(default_config.parameters["dither_type"], 0);

        let settings = PluginSettings::Dither {
            bit_depth: 2,
            noise_shaping: false,
            dither_type: 1,
            seed: 137,
        };
        let config = convert_dither(&settings, 96_000.0).unwrap();
        assert_eq!(config.parameters["bit_depth"], 2);
        assert_eq!(config.parameters["noise_shaping"], false);
        assert_eq!(config.parameters["dither_type"], 1);
        assert_eq!(config.parameters["seed"], 137);
        assert!(default_config.parameters["seed"].as_u64().unwrap() > 0);
        let saved = serde_json::to_value(&defaults).unwrap();
        let restored: PluginSettings = serde_json::from_value(saved).unwrap();
        assert_eq!(
            convert_dither(&restored, 48_000.0).unwrap().parameters,
            default_config.parameters
        );
        let legacy: PluginSettings = serde_json::from_value(json!({"Dither": {
            "bit_depth": 0, "noise_shaping": true, "dither_type": 0
        }}))
        .unwrap();
        assert!(
            convert_dither(&legacy, 48_000.0).unwrap().parameters["seed"]
                .as_u64()
                .unwrap()
                > 0
        );
        assert!(
            serde_json::from_value::<PluginSettings>(json!({"Dither": {
                "bit_depth": 0, "noise_shaping": true, "dither_type": 0, "seed": 2_147_483_648_u64
            }}))
            .is_err()
        );
    }

    #[test]
    fn saturation_appended_mode_reaches_engine_config() {
        let mut settings = PluginSettings::default_for(&PluginType::Saturation).unwrap();
        let PluginSettings::Saturation { mode, .. } = &mut settings else {
            unreachable!()
        };
        *mode = 4.0;

        let config = convert_saturation(&settings, 48_000.0).unwrap();
        assert_eq!(config.parameters["mode"], "Asymmetric");
    }

    #[test]
    fn saturation_advanced_settings_survive_engine_rebuild() {
        let mut settings = PluginSettings::default_for(&PluginType::Saturation).unwrap();
        let PluginSettings::Saturation {
            dynamic_amount,
            dynamic_attack_ms,
            dynamic_release_ms,
            dc_blocker,
            use_adaa,
            ..
        } = &mut settings
        else {
            unreachable!()
        };
        *dynamic_amount = 0.63;
        *dynamic_attack_ms = 37.0;
        *dynamic_release_ms = 271.0;
        *dc_blocker = false;
        *use_adaa = false;

        let config = convert_saturation(&settings, 48_000.0).unwrap();
        assert_eq!(config.parameters["dynamic_amount"], 0.63_f32);
        assert_eq!(config.parameters["dynamic_attack_ms"], 37.0_f32);
        assert_eq!(config.parameters["dynamic_release_ms"], 271.0_f32);
        assert_eq!(config.parameters["dc_blocker_enabled"], false);
        assert_eq!(config.parameters["use_adaa"], false);
        let rebuilt: sotf_plugins::SaturationPluginParams =
            serde_json::from_value(config.parameters).unwrap();
        assert_eq!(rebuilt.dynamic_amount, 0.63_f32);
        assert_eq!(rebuilt.dynamic_attack_ms, 37.0_f32);
        assert_eq!(rebuilt.dynamic_release_ms, 271.0_f32);
        assert!(!rebuilt.dc_blocker_enabled);
        assert!(!rebuilt.use_adaa);
    }

    #[test]
    fn pnd_legacy_engine_selector_has_one_duration_preserving_conversion() {
        let mut converted = Vec::new();
        for legacy in [false, true] {
            let settings: PluginSettings = serde_json::from_value(serde_json::json!({
                "Pnd": {
                    "phase_vocoder": legacy
                }
            }))
            .expect("deserialize legacy PND settings");
            let config = convert_pnd(&settings, 48_000.0).expect("convert PND settings");
            assert!(config.parameters.get("phase_vocoder").is_none());
            converted.push(config.parameters);
        }
        assert_eq!(converted[0], converted[1]);
    }

    #[test]
    fn pnd_neural_configuration_survives_typed_engine_conversion() {
        let neural = serde_json::json!({
            "model_path": "models/crepe-tiny.onnx", "sha256": "a".repeat(64),
            "min_confidence": 0.8_f32, "max_age_ms": 150.0,
            "max_deviation_cents": 100.0, "source_channel": 1
        });
        let settings: PluginSettings = serde_json::from_value(serde_json::json!({
            "Pnd": { "reference_frequency_hz": 440.0, "neural_pitch": neural }
        }))
        .unwrap();
        let config = convert_pnd(&settings, 96_000.0).unwrap();
        assert_eq!(config.parameters["neural_pitch"], neural);
        let params: sotf_plugins::PndPluginParams =
            serde_json::from_value(config.parameters).unwrap();
        let adopted = params.neural_pitch.unwrap();
        assert_eq!(adopted.source_channel, 1);
        assert_eq!(adopted.sha256, "a".repeat(64));
        assert_eq!(adopted.min_confidence, 0.8);
    }
}

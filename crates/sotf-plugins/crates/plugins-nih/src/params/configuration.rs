//! Restore construction settings on the control thread before starting audio.

use super::DynamicParams;
use serde_json::{Map, Value};
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::plugin::Plugin;

/// Construct the DSP instance represented by persisted DAW parameter state.
///
/// This allocates and may rebuild filters. Call only from the host's activation
/// lifecycle, never from the audio callback.
///
/// # Errors
/// Returns an error when saved state cannot be restored or requires an
/// unsupported channel layout.
#[doc(hidden)]
pub fn create_plugin(
    name: &str,
    sample_rate: f64,
    params: &DynamicParams,
) -> Result<Box<dyn Plugin>, String> {
    create_plugin_with_input_channels(
        name,
        sample_rate,
        params,
        crate::wrapper::plugin_constructor_channels(name),
    )
}

/// Construct a DSP instance with a selected native input width.
///
/// Crossover uses the negotiated audio layout to size its channel filters.
/// This work belongs to initialization, never the audio callback.
///
/// # Errors
/// Returns an error when the selected width or saved route is invalid.
#[doc(hidden)]
pub fn create_plugin_with_input_channels(
    name: &str,
    sample_rate: f64,
    params: &DynamicParams,
    selected_input_channels: usize,
) -> Result<Box<dyn Plugin>, String> {
    create_plugin_with_key_bus(name, sample_rate, params, selected_input_channels, true)
}

/// Construct a DSP instance for a negotiated layout, where
/// `key_bus_selected` reports whether the layout carries an auxiliary key
/// input beyond the main program width.
///
/// Gate/DeEsser external detection doubles the DSP input width, so a saved
/// external-key request on a layout without a key bus defers to internal
/// detection for this candidate. The host-visible parameter keeps its
/// value and takes effect when the host selects the key layout.
///
/// # Errors
/// Returns an error when saved state cannot be restored or requires an
/// unsupported channel layout.
#[doc(hidden)]
pub fn create_plugin_with_key_bus(
    name: &str,
    sample_rate: f64,
    params: &DynamicParams,
    selected_input_channels: usize,
    key_bus_selected: bool,
) -> Result<Box<dyn Plugin>, String> {
    let constructor_channels = if name == "AmbisonicsDecoder" {
        let order = params
            .value("order")
            .and_then(|value| value.as_int())
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| "Ambisonics order is missing or invalid".to_string())?;
        let target_layout = params
            .value("target_layout")
            .and_then(|value| value.as_int())
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| "Ambisonics target layout is missing or invalid".to_string())?;
        if target_layout == crate::params::ambisonics_custom::AMBISONICS_CUSTOM_TARGET_INDEX {
            if !(1..=7).contains(&order) {
                return Err("Ambisonics layout is outside the supported range".to_string());
            }
            (order + 1) * (order + 1)
        } else {
            crate::wrapper::ambisonics_io_channels(order, target_layout)
                .ok_or_else(|| "Ambisonics layout is outside the supported range".to_string())?
                .0
        }
    } else if name == "Crossover" {
        if !(1..=16).contains(&selected_input_channels) {
            return Err(format!(
                "Crossover input width {selected_input_channels} is outside 1..=16"
            ));
        }
        selected_input_channels
    } else {
        let default_channels = crate::wrapper::plugin_constructor_channels(name);
        if selected_input_channels != default_channels {
            return Err(format!(
                "{name} does not support a selected input width of {selected_input_channels}"
            ));
        }
        default_channels
    };

    let config = match name {
        "EQ" => crate::wrapper::eq_config_json(|id| params.value(id)),
        "LinearPhaseEQ" => params.linear_phase_eq_config_json()?,
        "Crossover" => crossover_constructor_config(params, constructor_channels, None)?,
        _ => constructor_config(name, params)?,
    };
    let config = if matches!(name, "Gate" | "DeEsser") && !key_bus_selected {
        let mut deferred: Map<String, Value> = serde_json::from_str(&config)
            .map_err(|error| format!("{name} configuration: {error}"))?;
        deferred.insert("sidechain_external".into(), Value::Bool(false));
        serde_json::to_string(&deferred).map_err(|error| error.to_string())?
    } else {
        config
    };
    let factory_name = if name == "FletcherMunson" {
        // Both packaged variants expose the LoudnessCompensation parameter
        // schema, including its mode. The legacy JSON compatibility format
        // cannot represent that complete saved state.
        "LoudnessCompensation"
    } else {
        name
    };
    let mut plugin =
        plugins_bridge::create_plugin(factory_name, constructor_channels, sample_rate, &config)?;
    if name == "Crossover" {
        // The fixed native schema is converted to a complete typed config
        // before construction. Runtime IDs differ by topology, so replaying
        // its structural choices through legacy scalar setters is incorrect.
    } else if name == "EQ" {
        crate::wrapper::apply_eq_structural(plugin.as_mut(), |id| params.value(id))?;
    } else if name != "LinearPhaseEQ" {
        restore_structural_values(name, params, plugin.as_mut(), key_bus_selected)?;
    }
    if name == "Crossover" {
        let actual = (plugin.input_channels(), plugin.output_channels());
        let expected_outputs = crossover_expected_output_channels(params, constructor_channels)?;
        if actual != (constructor_channels, expected_outputs) {
            return Err(format!(
                "Crossover native settings require {constructor_channels} input/{expected_outputs} output channels, got {}/{}",
                actual.0, actual.1
            ));
        }
        return Ok(plugin);
    }
    let expected_layout = if name == "AmbisonicsDecoder" {
        let order = params
            .value("order")
            .and_then(|value| value.as_int())
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| "Ambisonics order is missing or invalid".to_string())?;
        let target_layout = params
            .value("target_layout")
            .and_then(|value| value.as_int())
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| "Ambisonics target layout is missing or invalid".to_string())?;
        if target_layout == crate::params::ambisonics_custom::AMBISONICS_CUSTOM_TARGET_INDEX {
            if !(1..=7).contains(&order) {
                return Err("Ambisonics layout is outside the supported range".to_string());
            }
            let geometry = params
                .ambisonics_custom_layout_for_construction()?
                .ok_or_else(|| {
                    "Ambisonics target layout 8 requires staged custom geometry".to_string()
                })?;
            ((order + 1) * (order + 1), geometry.total_channels())
        } else {
            crate::wrapper::ambisonics_io_channels(order, target_layout)
                .ok_or_else(|| "Ambisonics layout is outside the supported range".to_string())?
        }
    } else if name == "BandSplit" {
        let index = params
            .value("num_bands")
            .and_then(|value| value.as_int())
            .and_then(|value| usize::try_from(value).ok())
            .filter(|index| *index < 3)
            .ok_or_else(|| "BandSplit band-count choice is missing or invalid".to_string())?;
        (2, (index + 2) * 2)
    } else {
        crate::wrapper::plugin_io_channels(name)
    };
    let actual_layout = (plugin.input_channels(), plugin.output_channels());
    // Gate and DeEsser both expose an optional external key bus as 4-in/2-out.
    // The wrapper advertises 2-in/2-out; the 4-channel DSP geometry is valid.
    let external_sidechain_layout =
        (name == "Gate" || name == "DeEsser") && actual_layout == (4, 2);
    if actual_layout != expected_layout && !external_sidechain_layout {
        return Err(format!(
            "{name} saved state requires {} input/{} output channels; this wrapper supports {} input/{} output channels",
            actual_layout.0, actual_layout.1, expected_layout.0, expected_layout.1
        ));
    }
    Ok(plugin)
}

/// Construct an upmixer using the exact speaker roles negotiated by the host.
#[doc(hidden)]
pub fn create_native_upmixer_plugin(
    sample_rate: f64,
    params: &DynamicParams,
    pair: crate::wrapper::native_upmixer_layout::LayoutPair,
) -> Result<Box<dyn Plugin>, String> {
    use crate::wrapper::native_upmixer_layout::SpeakerLayout;
    use sotf_host::speaker_config::{ChannelLayout, get_speaker_config};

    let mut config: Map<String, Value> =
        serde_json::from_str(&constructor_config("Upmixer", params)?)
            .map_err(|error| format!("upmixer configuration: {error}"))?;
    config.insert(
        "speaker_config".into(),
        Value::String(pair.output.id().into()),
    );
    if pair.input == SpeakerLayout::Stereo {
        config.insert("bass_mode".into(), Value::String("off".into()));
    } else {
        // Keep the host's stereo setting, but prepare the negotiated surround output.
        config.insert("binaural_preview".into(), Value::Bool(false));
        let speakers = get_speaker_config(pair.input.id()).ok_or("unknown upmixer input layout")?;
        let layout = ChannelLayout::from_speaker_config(speakers)?;
        config.insert(
            "input_layout".into(),
            serde_json::to_value(layout).map_err(|error| error.to_string())?,
        );
    }
    let config = serde_json::to_string(&config).map_err(|error| error.to_string())?;
    let mut plugin =
        plugins_bridge::create_plugin("Upmixer", pair.input.channels(), sample_rate, &config)?;
    restore_structural_values("Upmixer", params, plugin.as_mut(), true)?;
    if (plugin.input_channels(), plugin.output_channels())
        != (pair.input.channels(), pair.output.channels())
    {
        return Err("upmixer DSP does not match the negotiated speaker layout".into());
    }
    Ok(plugin)
}

/// Construct a native EQ candidate for one negotiated, equal-width speaker
/// layout and a validated committed stereo-pair route.
///
/// This constructor is called only from the host initialization lifecycle. It
/// does not run from the audio callback.
#[doc(hidden)]
pub fn create_native_eq_plugin(
    sample_rate: f64,
    params: &DynamicParams,
    selected_input_channels: usize,
    route: &super::EqPairRoute,
) -> Result<Box<dyn Plugin>, String> {
    if !(1..=16).contains(&selected_input_channels) {
        return Err(format!(
            "EQ native input width {selected_input_channels} is outside 1..=16"
        ));
    }
    let config = crate::wrapper::eq_config_json_with_native_route(|id| params.value(id), route)?;
    let mut plugin =
        plugins_bridge::create_plugin("EQ", selected_input_channels, sample_rate, &config)?;
    crate::wrapper::apply_eq_structural(plugin.as_mut(), |id| params.value(id))?;
    let actual = (plugin.input_channels(), plugin.output_channels());
    if actual != (selected_input_channels, selected_input_channels) {
        return Err(format!(
            "EQ native layout requires {selected_input_channels} input/{selected_input_channels} output channels, got {}/{}",
            actual.0, actual.1
        ));
    }
    Ok(plugin)
}

/// Build and fully prepare a Convolution candidate for the native editor.
/// The caller must run this on a control/background thread, never from process.
#[cfg(feature = "convolution")]
pub(crate) fn create_convolution_editor_candidate(
    params: &DynamicParams,
    ir_path: Option<&std::path::Path>,
    true_stereo: bool,
    sample_rate: f64,
    max_frames: usize,
) -> Result<Box<dyn Plugin>, String> {
    if !sample_rate.is_finite() || sample_rate <= 0.0 || max_frames == 0 {
        return Err("Convolution editor requires an initialized audio configuration".to_string());
    }
    let ir_file = ir_path
        .map(|path| {
            path.to_str()
                .map(str::to_string)
                .ok_or_else(|| "Impulse response path is not valid UTF-8".to_string())
        })
        .transpose()?
        .unwrap_or_default();
    let serialized = constructor_config("Convolution", params)?;
    let mut config: Value = serde_json::from_str(&serialized)
        .map_err(|error| format!("Convolution editor configuration: {error}"))?;
    let config = config
        .as_object_mut()
        .ok_or_else(|| "Convolution editor configuration is not an object".to_string())?;
    config.insert("ir_file".to_string(), Value::String(ir_file));
    config.insert("true_stereo".to_string(), Value::Bool(true_stereo));
    let serialized = serde_json::to_string(config)
        .map_err(|error| format!("Convolution editor configuration: {error}"))?;

    let plugin = plugins_bridge::create_plugin("Convolution", 2, sample_rate, &serialized)?;
    let mut plugin = plugins_bridge::prepare_standalone_plugin(plugin, max_frames)?;
    plugin.initialize(sample_rate)?;
    params.sync_to_plugin(plugin.as_mut())?;
    if plugin.input_channels() != 2 || plugin.output_channels() != 2 {
        return Err(format!(
            "Convolution editor candidate has unsupported {} input/{} output channels",
            plugin.input_channels(),
            plugin.output_channels()
        ));
    }
    Ok(plugin)
}

fn canonical_id<'a>(name: &str, id: &'a str) -> &'a str {
    match (name, id) {
        ("Crossfeed", "crossfeed_mode") => "mode",
        ("Crossfeed", "crossfeed_preset") => "preset",
        ("BandSplit", "crossover_type") => "type",
        ("SpectralCompressor", "fft_size") => "fft_size_index",
        _ => id,
    }
}

fn scalar_json(value: ParameterValue) -> Value {
    match value {
        ParameterValue::Float(value) => Value::from(value),
        ParameterValue::Int(value) => Value::from(value),
        ParameterValue::Bool(value) => Value::from(value),
        ParameterValue::String(value) => Value::from(value),
    }
}

/// Construct a Crossover using the host's accepted geometry while keeping
/// pending parameter values intact for the next layout negotiation.
#[doc(hidden)]
pub fn create_crossover_with_geometry(
    sample_rate: f64,
    params: &DynamicParams,
    input_channels: usize,
    geometry: (i32, i32, i32),
    output_bands: usize,
) -> Result<Box<dyn Plugin>, String> {
    let config = crossover_constructor_config(params, input_channels, Some(geometry))?;
    let plugin = plugins_bridge::create_plugin("Crossover", input_channels, sample_rate, &config)?;
    if plugin.input_channels() != input_channels
        || plugin.output_channels() != input_channels * output_bands
    {
        return Err("Crossover DSP does not match the accepted host layout".into());
    }
    Ok(plugin)
}

fn crossover_constructor_config(
    params: &DynamicParams,
    input_channels: usize,
    geometry: Option<(i32, i32, i32)>,
) -> Result<String, String> {
    use sotf_plugins::param_specs::crossover::CROSSOVER_TYPES;

    let int_value = |id: &str| match params.value(id) {
        Some(ParameterValue::Int(value)) => Ok(value),
        _ => Err(format!(
            "Crossover integer parameter '{id}' is missing or invalid"
        )),
    };
    let float_value = |id: &str| match params.value(id) {
        Some(ParameterValue::Float(value)) => Ok(value),
        _ => Err(format!(
            "Crossover float parameter '{id}' is missing or invalid"
        )),
    };
    let family_index = usize::try_from(int_value("family")?)
        .map_err(|_| "Crossover family choice is negative".to_string())?;
    let family = CROSSOVER_TYPES
        .get(family_index)
        .ok_or_else(|| format!("Crossover family choice {family_index} is out of range"))?;
    let (mode, topology_value, band_count) = match geometry {
        Some(geometry) => geometry,
        None => (
            int_value("mode")?,
            int_value("topology")?,
            int_value("band_count")?,
        ),
    };
    let output = match mode {
        0 => "lowpass",
        1 => "highpass",
        2 => "both",
        index => return Err(format!("Crossover output choice {index} is out of range")),
    };
    let topology = match topology_value {
        0 => "bands",
        1 => "per_channel",
        index => return Err(format!("Crossover topology choice {index} is out of range")),
    };
    let band_count_index = usize::try_from(band_count)
        .map_err(|_| "Crossover band-count choice is negative".to_string())?;
    if band_count_index > 2 {
        return Err(format!(
            "Crossover band-count choice {band_count_index} is out of range"
        ));
    }
    let fir_taps = usize::try_from(int_value("fir_taps")?)
        .map_err(|_| "Crossover FIR tap count is negative".to_string())?;
    if !(31..=16_385).contains(&fir_taps) {
        return Err(format!(
            "Crossover FIR tap count {fir_taps} is outside 31..=16385"
        ));
    }

    let mut extra_frequencies = Vec::with_capacity(band_count_index);
    if band_count_index >= 1 {
        extra_frequencies.push(float_value("frequency_2")?);
    }
    if band_count_index >= 2 {
        extra_frequencies.push(float_value("frequency_3")?);
    }
    // Band cutoffs are independent host controls whose identity is their
    // rank, so any in-range combination must construct: sort the active
    // cutoffs and separate duplicates by the 1 Hz spec step. Host-visible
    // NIH values are unchanged; only this candidate's band order is
    // canonicalized.
    let mut band_frequencies = vec![float_value("frequency")?];
    band_frequencies.extend_from_slice(&extra_frequencies);
    band_frequencies.sort_by(f32::total_cmp);
    for index in 1..band_frequencies.len() {
        if band_frequencies[index] <= band_frequencies[index - 1] {
            band_frequencies[index] = (band_frequencies[index - 1] + 1.0).min(20_000.0);
        }
    }
    for index in (0..band_frequencies.len() - 1).rev() {
        if band_frequencies[index] >= band_frequencies[index + 1] {
            band_frequencies[index] = (band_frequencies[index + 1] - 1.0).max(20.0);
        }
    }
    let frequency = band_frequencies[0];
    extra_frequencies.copy_from_slice(&band_frequencies[1..]);
    let channel_frequencies = (0..input_channels)
        .map(|channel| float_value(&format!("channel_frequency_{channel}")))
        .collect::<Result<Vec<_>, String>>()?;
    let channel_modes = (0..input_channels)
        .map(|channel| {
            let id = format!("channel_mode_{channel}");
            match int_value(&id)? {
                0 => Ok("lowpass"),
                1 => Ok("highpass"),
                2 => Ok("mute"),
                3 => Ok("passthrough"),
                index => Err(format!("Crossover {id} choice {index} is out of range")),
            }
        })
        .collect::<Result<Vec<_>, String>>()?;

    serde_json::to_string(&serde_json::json!({
        "type": family,
        "frequency": frequency,
        "output": output,
        "fir_taps": fir_taps,
        "topology": topology,
        "extra_frequencies": extra_frequencies,
        "channel_frequencies_hz": channel_frequencies,
        "channel_modes": channel_modes,
    }))
    .map_err(|error| format!("Crossover configuration: {error}"))
}

fn crossover_expected_output_channels(
    params: &DynamicParams,
    input_channels: usize,
) -> Result<usize, String> {
    let integer = |id: &str| match params.value(id) {
        Some(ParameterValue::Int(value)) => Ok(value),
        _ => Err(format!(
            "Crossover integer parameter '{id}' is missing or invalid"
        )),
    };
    let per_channel = integer("topology")? == 1;
    let active_bands = integer("mode")? == 2 && !per_channel;
    let band_count = if active_bands {
        usize::try_from(integer("band_count")?)
            .ok()
            .and_then(|index| index.checked_add(2))
            .filter(|count| (2..=4).contains(count))
            .ok_or_else(|| "Crossover band-count choice is missing or invalid".to_string())?
    } else {
        1
    };
    input_channels
        .checked_mul(band_count)
        .ok_or_else(|| "Crossover output channel count overflowed".to_string())
}

fn unsupported_legacy_default(
    name: &str,
    id: &str,
    value: &ParameterValue,
) -> Result<bool, String> {
    if name != "Compressor" || !matches!(id, "program_dependent_release" | "sidechain_external") {
        return Ok(false);
    }
    let default = crate::wrapper::get_param_specs(name)
        .iter()
        .find(|spec| spec.engine_key == id)
        .expect("legacy compressor schema entry exists");
    let matches_default = match value {
        ParameterValue::Float(value) => *value == default.default_f64() as f32,
        ParameterValue::Int(value) => *value == default.default_f64() as i32,
        ParameterValue::Bool(value) => *value == default.default_bool(),
        ParameterValue::String(_) => false,
    };
    if !matches_default {
        return Err(format!(
            "{name}.{id} is not implemented by this DSP and cannot restore a nondefault value"
        ));
    }
    Ok(true)
}

fn constructor_config(name: &str, params: &DynamicParams) -> Result<String, String> {
    let mut config = Map::new();
    let mut dynamic_bands = if name == "DynamicEQ" {
        let count = params
            .value("num_bands")
            .and_then(|value| value.as_int())
            .unwrap_or(4);
        vec![
            Map::new();
            usize::try_from(count).map_err(|_| "DynamicEQ band count must be positive")?
        ]
    } else {
        Vec::new()
    };
    for entry in params.sync_entries.iter().filter(|entry| !entry.realtime) {
        let id = canonical_id(name, entry.id.as_str());
        // Profile triggers are momentary commands, not construction state.
        if is_profile_command(name, id) {
            continue;
        }
        let value = if matches!(name, "Convolution" | "Upmixer") {
            params.initialization_value(entry.id.as_str())
        } else {
            params.value(entry.id.as_str())
        }
        .expect("owned parameter exists");
        if unsupported_legacy_default(name, id, &value)? {
            continue;
        }
        if name == "DynamicEQ"
            && let Some((band, field)) = dynamic_band_field(id)
        {
            if let Some(config) = dynamic_bands.get_mut(band) {
                config.insert(
                    field.to_string(),
                    dynamic_eq_constructor_value(field, value)?,
                );
            }
            // The host retains inactive band IDs for future band-count changes.
            continue;
        }
        let key = match (name, id) {
            ("Limiter", "lookahead") => "lookahead_ms",
            _ => id,
        };
        let value = if name == "BandSplit" {
            band_split_constructor_value(id, value)?
        } else if name == "DeEsser" {
            de_esser_constructor_value(id, value)?
        } else if name == "Upmixer" && id == "bass_mode" {
            match value.as_int() {
                Some(0) => Value::from("off"),
                Some(1) => Value::from("derived"),
                Some(2) => Value::from("managed"),
                _ => return Err("invalid upmixer bass mode".into()),
            }
        } else {
            scalar_json(value)
        };
        config.insert(key.to_string(), value);
    }
    if name == "Upmixer" {
        let mut source_mask = 0_u8;
        for (index, id) in [
            "bass_source_front_left",
            "bass_source_front_right",
            "bass_source_center",
            "bass_source_side_left",
            "bass_source_side_right",
            "bass_source_back_left",
            "bass_source_back_right",
        ]
        .into_iter()
        .enumerate()
        {
            let selected = config
                .remove(id)
                .and_then(|value| value.as_bool())
                .ok_or_else(|| format!("missing upmixer parameter {id}"))?;
            if selected {
                source_mask |= 1 << index;
            }
        }
        config.insert("bass_source_mask".into(), Value::from(source_mask));
    }
    if name == "BandSplit" {
        // The native cutoff is realtime, but the DSP needs an initial cutoff
        // before it can be constructed. Its legacy serde fallback is 1 kHz,
        // while the native default is 300 Hz. Use the requested native value;
        // the normal realtime sync still owns subsequent automation.
        for id in ["frequency", "frequency_2", "frequency_3"] {
            if let Some(value) = params.initialization_value(id) {
                config.insert(id.to_string(), scalar_json(value));
            }
        }
    }
    let initial_frequencies: &[&str] = match name {
        "Crossfeed" => &["bauer_fcut_hz", "mb_low_freq_hz", "mb_mid_high_freq_hz"],
        "StereoImager" => &["low_mid_freq", "mid_high_freq"],
        _ => &[],
    };
    for id in initial_frequencies {
        let value = params
            .initialization_value(id)
            .ok_or_else(|| format!("{name} frequency control '{id}' is missing"))?;
        config.insert((*id).to_string(), scalar_json(value));
    }
    if name == "DynamicEQ" {
        config.insert(
            "bands".to_string(),
            Value::Array(dynamic_bands.into_iter().map(Value::Object).collect()),
        );
    }
    if name == "Convolution" {
        let ir_file = params
            .convolution_ir_path_for_initialization()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        config.insert("ir_file".to_string(), Value::from(ir_file));
    }
    if name == "HissReducer" {
        match params.hiss_profile_for_construction() {
            Ok(Some(profile)) => {
                let blob = serde_json::to_value(&profile)
                    .map_err(|error| format!("HissReducer captured_profile: {error}"))?;
                config.insert("captured_profile".to_string(), blob);
            }
            Ok(None) => {}
            Err(error) => return Err(error),
        }
    }
    if name == "AmbisonicsDecoder" {
        // Target 8 carries user geometry in `custom_layout`; named targets
        // ignore the carrier entirely so stale staged geometry can never
        // block a named construction.
        let custom_selected = params
            .value("target_layout")
            .and_then(|value| value.as_int())
            .and_then(|value| usize::try_from(value).ok())
            == Some(crate::params::ambisonics_custom::AMBISONICS_CUSTOM_TARGET_INDEX);
        if custom_selected {
            match params.ambisonics_custom_layout_for_construction()? {
                Some(geometry) => {
                    let layout = serde_json::to_value(&geometry)
                        .map_err(|error| format!("AmbisonicsDecoder custom_layout: {error}"))?;
                    config.insert("custom_layout".to_string(), layout);
                }
                None => {
                    return Err(
                        "Ambisonics target layout 8 requires staged custom geometry".to_string()
                    );
                }
            }
        }
    }
    serde_json::to_string(&config).map_err(|error| format!("{name} configuration: {error}"))
}

fn band_split_constructor_value(id: &str, value: ParameterValue) -> Result<Value, String> {
    match (id, value) {
        ("type", ParameterValue::Int(index)) => match index {
            0 => Ok(Value::from("LR24")),
            1 => Ok(Value::from("LR48")),
            _ => Err(format!("BandSplit type choice {index} is outside 0..=1")),
        },
        ("recombination_mode", ParameterValue::Int(index)) => match index {
            0 => Ok(Value::from("legacy_cascade")),
            1 => Ok(Value::from("phase_compensated")),
            _ => Err(format!(
                "BandSplit recombination mode choice {index} is outside 0..=1"
            )),
        },
        ("num_bands", ParameterValue::Int(index)) => match index {
            0..=2 => Ok(Value::from(index + 2)),
            _ => Err(format!(
                "BandSplit band-count choice {index} is outside 0..=2"
            )),
        },
        (_, value) => Ok(scalar_json(value)),
    }
}

fn de_esser_constructor_value(id: &str, value: ParameterValue) -> Result<Value, String> {
    // Native Choice integers map to the DSP's stable String spellings.
    match (id, value) {
        ("mode", ParameterValue::Int(0)) => Ok(Value::from("Wideband")),
        ("mode", ParameterValue::Int(1)) => Ok(Value::from("Split-Band")),
        ("mode", ParameterValue::Int(index)) => {
            Err(format!("DeEsser mode choice {index} is outside 0..=1"))
        }
        ("split_topology", ParameterValue::Int(0)) => Ok(Value::from("Minimum-Phase")),
        ("split_topology", ParameterValue::Int(1)) => Ok(Value::from("Linear-Phase")),
        ("split_topology", ParameterValue::Int(index)) => Err(format!(
            "DeEsser split topology choice {index} is outside 0..=1"
        )),
        (_, value) => Ok(scalar_json(value)),
    }
}

fn dynamic_eq_constructor_value(field: &str, value: ParameterValue) -> Result<Value, String> {
    if field != "shape" && field != "placement" {
        return Ok(scalar_json(value));
    }

    match (field, value) {
        ("shape", ParameterValue::Int(0)) => Ok(Value::from("peak")),
        ("shape", ParameterValue::Int(1)) => Ok(Value::from("low_shelf")),
        ("shape", ParameterValue::Int(2)) => Ok(Value::from("high_shelf")),
        ("shape", ParameterValue::Int(3)) => Ok(Value::from("tilt")),
        ("shape", ParameterValue::Int(index)) => {
            Err(format!("DynamicEQ shape choice {index} is outside 0..=3"))
        }
        ("shape", _) => Err("DynamicEQ shape choice must be an integer".to_string()),
        ("placement", ParameterValue::Int(0)) => Ok(Value::from("stereo")),
        ("placement", ParameterValue::Int(1)) => Ok(Value::from("left")),
        ("placement", ParameterValue::Int(2)) => Ok(Value::from("right")),
        ("placement", ParameterValue::Int(3)) => Ok(Value::from("mid")),
        ("placement", ParameterValue::Int(4)) => Ok(Value::from("side")),
        ("placement", ParameterValue::Int(index)) => Err(format!(
            "DynamicEQ placement choice {index} is outside 0..=4"
        )),
        ("placement", _) => Err("DynamicEQ placement choice must be an integer".to_string()),
        _ => unreachable!("guarded by the field check above"),
    }
}

fn dynamic_band_field(id: &str) -> Option<(usize, &str)> {
    let (band, field) = id.strip_prefix("band_")?.split_once('_')?;
    Some((band.parse().ok()?, field))
}

fn is_profile_command(name: &str, id: &str) -> bool {
    matches!(name, "Denoiser" | "HissReducer") && matches!(id, "learn_noise" | "clear_profile")
}

fn restore_structural_values(
    name: &str,
    params: &DynamicParams,
    plugin: &mut dyn Plugin,
    key_bus_selected: bool,
) -> Result<(), String> {
    for entry in params.sync_entries.iter().filter(|entry| !entry.realtime) {
        let id = canonical_id(name, entry.id.as_str());
        if matches!(name, "Gate" | "DeEsser") && !key_bus_selected && id == "sidechain_external" {
            continue;
        }
        if name == "Upmixer" {
            if plugin.input_channels() > 2 && id == "binaural_preview" {
                continue;
            }
            if plugin.input_channels() == 2 && id == "bass_mode" {
                continue;
            }
        }
        // Never replay saved momentary commands during activation.
        if is_profile_command(name, id) {
            continue;
        }
        let mut expected = params
            .initialization_value(entry.id.as_str())
            .expect("owned parameter exists");
        if unsupported_legacy_default(name, id, &expected)? {
            continue;
        }
        if name == "DynamicEQ"
            && let Some((band, _)) = dynamic_band_field(id)
            && band
                >= params
                    .value("num_bands")
                    .and_then(|value| value.as_int())
                    .unwrap_or(4) as usize
        {
            continue;
        }
        let parameter_id = ParameterId::from(id);
        // Some constructors accept choice indices while their runtime getter
        // exposes canonical strings. Translation happens only during activation.
        if matches!(
            plugin.get_parameter(&parameter_id),
            Some(ParameterValue::String(_))
        ) && let ParameterValue::Int(index) = expected
        {
            let label = crate::wrapper::get_param_specs(name)
                .iter()
                .find_map(|spec| {
                    if spec.engine_key != id {
                        return None;
                    }
                    match spec.param_type {
                        sotf_host::param_specs::ParamType::Choice { labels, .. } => {
                            usize::try_from(index)
                                .ok()
                                .and_then(|index| labels.get(index))
                                .copied()
                        }
                        _ => None,
                    }
                })
                .ok_or_else(|| format!("{name}.{id} has no label for choice index {index}"))?;
            expected = ParameterValue::String(label.to_string());
        }
        if plugin.get_parameter(&parameter_id).as_ref() != Some(&expected) {
            plugin
                .set_parameter(parameter_id.clone(), expected.clone())
                .map_err(|error| format!("Cannot restore {name}.{id}: {error}"))?;
        }
        if plugin.get_parameter(&parameter_id).as_ref() != Some(&expected) {
            return Err(format!(
                "{name}.{id} did not retain its saved structural value"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn band_split_params(overrides: &[(&str, f64)]) -> std::sync::Arc<DynamicParams> {
        let bridge = plugins_bridge::param_bridge::ParamBridge::new(
            crate::wrapper::get_param_specs("BandSplit"),
        );
        let mut infos = (0..bridge.count())
            .filter_map(|index| bridge.info(index))
            .collect::<Vec<_>>();
        for info in &mut infos {
            info.id = crate::wrapper::legacy_external_param_id("BandSplit", &info.id).into_owned();
            if let Some((_, value)) = overrides.iter().find(|(id, _)| *id == info.id) {
                info.default_value = *value;
            }
        }
        DynamicParams::from_infos(&infos)
    }

    #[test]
    fn bandsplit_constructor_translates_choices_and_builds_selected_widths() {
        for (band_index, num_bands) in [(0, 2), (1, 3), (2, 4)] {
            for (type_index, crossover_type) in [(0, "LR24"), (1, "LR48")] {
                for (mode_index, mode) in [(0, "legacy_cascade"), (1, "phase_compensated")] {
                    let params = band_split_params(&[
                        ("crossover_type", type_index as f64),
                        ("recombination_mode", mode_index as f64),
                        ("num_bands", band_index as f64),
                    ]);
                    let config: Value =
                        serde_json::from_str(&constructor_config("BandSplit", &params).unwrap())
                            .unwrap();
                    assert_eq!(config["type"], crossover_type);
                    assert_eq!(config["recombination_mode"], mode);
                    assert_eq!(config["num_bands"], num_bands);

                    let plugin = create_plugin("BandSplit", 48_000.0, &params).unwrap();
                    assert_eq!(
                        (plugin.input_channels(), plugin.output_channels()),
                        (2, num_bands * 2)
                    );
                    assert_eq!(
                        plugin.get_parameter(&ParameterId::from("num_bands")),
                        Some(ParameterValue::Int(band_index))
                    );
                    assert_eq!(
                        plugin.get_parameter(&ParameterId::from("recombination_mode")),
                        Some(ParameterValue::Int(mode_index))
                    );
                    assert_eq!(
                        plugin.get_parameter(&ParameterId::from("type")),
                        Some(ParameterValue::Int(type_index))
                    );
                }
            }
        }
    }

    fn dynamic_eq_params(
        num_bands: usize,
        shape_indices: &[i32],
        shelf_slopes: &[f64],
        placement_indices: &[i32],
    ) -> std::sync::Arc<DynamicParams> {
        assert_eq!(shape_indices.len(), 8);
        assert_eq!(shelf_slopes.len(), 8);
        assert_eq!(placement_indices.len(), 8);
        let config = if num_bands == 4 {
            "{}".to_string()
        } else {
            serde_json::json!({ "num_bands": num_bands }).to_string()
        };
        let mut plugin = plugins_bridge::create_plugin("DynamicEQ", 2, 48_000.0, &config).unwrap();
        plugin.initialize(48_000.0).unwrap();
        let mut infos = plugin
            .parameters()
            .iter()
            .filter_map(crate::wrapper::bridged_info_from_parameter)
            .collect::<Vec<_>>();
        for info in &mut infos {
            info.id = crate::wrapper::legacy_external_param_id("DynamicEQ", &info.id).into_owned();
            if info.id == "num_bands" {
                info.default_value = num_bands as f64;
            } else if let Some((band, field)) = dynamic_band_field(&info.id) {
                if field == "shape" {
                    info.default_value = f64::from(shape_indices[band]);
                } else if field == "shelf_slope" {
                    info.default_value = shelf_slopes[band];
                } else if field == "placement" {
                    info.default_value = f64::from(placement_indices[band]);
                }
            }
        }
        DynamicParams::from_infos(&infos)
    }

    #[test]
    fn dynamiceq_constructor_serializes_all_shapes_and_late_band_slots() {
        let default_params = dynamic_eq_params(4, &[0; 8], &[1.0; 8], &[0; 8]);
        let default_config = constructor_config("DynamicEQ", &default_params).unwrap();
        println!("AUD139 DynamicEQ default constructor JSON: {default_config}");
        let parsed_default: Value = serde_json::from_str(&default_config).unwrap();
        assert_eq!(parsed_default["bands"].as_array().unwrap().len(), 4);
        let mut integer_shape_config = parsed_default.clone();
        integer_shape_config["bands"][0]["shape"] = Value::from(0);
        let integer_shape_json = serde_json::to_string(&integer_shape_config).unwrap();
        let integer_shape_error =
            match plugins_bridge::create_plugin("DynamicEQ", 2, 48_000.0, &integer_shape_json) {
                Ok(_) => panic!("integer DynamicEQ shape unexpectedly parsed"),
                Err(error) => error,
            };
        println!(
            "AUD139 pre-fix DynamicEQ constructor JSON: {integer_shape_json}; parse error: {integer_shape_error}"
        );
        assert!(integer_shape_error.to_string().contains("expected value"));
        let default_plugin = create_plugin("DynamicEQ", 48_000.0, &default_params).unwrap();
        assert_eq!(default_plugin.output_channels(), 2);

        let shape_indices = [0, 1, 2, 3, 0, 1, 2, 3];
        let shelf_slopes = [0.12, 0.23, 0.34, 0.45, 0.56, 0.67, 0.78, 0.89];
        let placement_indices = [0, 1, 2, 3, 4, 0, 1, 2];
        let params = dynamic_eq_params(8, &shape_indices, &shelf_slopes, &placement_indices);
        let config = constructor_config("DynamicEQ", &params).unwrap();
        let parsed: Value = serde_json::from_str(&config).unwrap();
        let bands = parsed["bands"].as_array().unwrap();
        assert_eq!(bands.len(), 8);
        for (index, band) in bands.iter().enumerate() {
            let shape = match shape_indices[index] {
                0 => "peak",
                1 => "low_shelf",
                2 => "high_shelf",
                3 => "tilt",
                _ => unreachable!(),
            };
            let placement = match placement_indices[index] {
                0 => "stereo",
                1 => "left",
                2 => "right",
                3 => "mid",
                4 => "side",
                _ => unreachable!(),
            };
            let stored_slope = shelf_slopes[index] as f32;
            assert_eq!(band["shape"], shape, "band {index} shape encoding");
            assert_eq!(
                band["placement"], placement,
                "band {index} placement encoding"
            );
            assert_eq!(
                band["shelf_slope"].as_f64().unwrap() as f32,
                stored_slope,
                "band {index} slope encoding"
            );
        }

        let restored = create_plugin("DynamicEQ", 48_000.0, &params).unwrap();
        assert_eq!(
            restored.get_parameter(&ParameterId::from("band_7_shape")),
            Some(ParameterValue::Int(3))
        );
        assert_eq!(
            restored.get_parameter(&ParameterId::from("band_7_shelf_slope")),
            Some(ParameterValue::Float(0.89_f32))
        );
        assert_eq!(
            restored.get_parameter(&ParameterId::from("band_7_placement")),
            Some(ParameterValue::Int(2))
        );
        assert!(dynamic_eq_constructor_value("shape", ParameterValue::Int(4)).is_err());
        assert!(dynamic_eq_constructor_value("shape", ParameterValue::Bool(true)).is_err());
        assert!(dynamic_eq_constructor_value("placement", ParameterValue::Int(5)).is_err());
        assert!(dynamic_eq_constructor_value("placement", ParameterValue::Bool(true)).is_err());
    }
}

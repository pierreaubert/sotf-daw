use super::identity::identity_matrix_parameters;
use roomeq_model::{ChannelDspChain, PluginConfigWrapper as DspPluginConfig};

/// Lower a linear `RoomEQ` plugin for native execution.
///
/// Native `gain` has no polarity parameter; when `"invert": true` is present,
/// lower it to a static signed diagonal `matrix` matching `physical.rs` semantics
/// so polarity inversion is never silently dropped.
pub(super) fn lower_linear_plugin(
    plugin: &DspPluginConfig,
    channel_count: usize,
) -> anyhow::Result<(String, serde_json::Value)> {
    if plugin.plugin_type == "gain" {
        let invert = match plugin.parameters.get("invert") {
            None | Some(serde_json::Value::Null) => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| anyhow::anyhow!("invalid gain polarity"))?,
        };
        if invert {
            let gain_db = match plugin.parameters.get("gain_db") {
                None | Some(serde_json::Value::Null) => 0.0,
                Some(value) => value
                    .as_f64()
                    .ok_or_else(|| anyhow::anyhow!("invalid gain_db on inverted gain"))?,
            };
            let scalar = -10.0_f64.powf(gain_db / 20.0);
            if !gain_db.is_finite() || !(scalar as f32).is_finite() {
                anyhow::bail!("inverted gain is not representable by native matrix");
            }
            let mut parameters = identity_matrix_parameters(channel_count, "room_eq_signed_gain");
            for index in 0..channel_count {
                parameters["matrix"][index * channel_count + index] =
                    serde_json::json!(scalar as f32);
            }
            return Ok(("matrix".to_string(), parameters));
        }
    }
    Ok((plugin.plugin_type.clone(), plugin.parameters.clone()))
}

pub(super) fn append_channel_dsp_graph_branch<'a, F, I>(
    add_node: &mut F,
    edges: &mut Vec<sotf_audio::engine::PluginGraphEdgeConfig>,
    start: usize,
    chain: Option<&ChannelDspChain>,
    plugins: I,
    channel_count: usize,
    channel_name: &str,
) -> anyhow::Result<usize>
where
    F: FnMut(String, serde_json::Value, usize) -> usize,
    I: IntoIterator<Item = &'a DspPluginConfig>,
{
    let mut prev = start;
    if let Some(drivers) = chain.and_then(|chain| chain.drivers.as_ref())
        && !drivers.is_empty()
    {
        let label = format!("room_eq_driver_sum_{channel_name}");
        let driver_sum = add_node(
            "matrix".to_string(),
            identity_matrix_parameters(channel_count, &label),
            channel_count,
        );
        for driver in drivers {
            let mut driver_prev = start;
            for plugin in &driver.plugins {
                let (plugin_type, parameters) = lower_linear_plugin(plugin, channel_count)?;
                let node = add_node(plugin_type, parameters, channel_count);
                edges.push(sotf_audio::engine::PluginGraphEdgeConfig::new(
                    driver_prev,
                    node,
                ));
                driver_prev = node;
            }
            edges.push(sotf_audio::engine::PluginGraphEdgeConfig::new(
                driver_prev,
                driver_sum,
            ));
        }
        prev = driver_sum;
    }

    for plugin in plugins {
        let (plugin_type, parameters) = lower_linear_plugin(plugin, channel_count)?;
        let node = add_node(plugin_type, parameters, channel_count);
        edges.push(sotf_audio::engine::PluginGraphEdgeConfig::new(prev, node));
        prev = node;
    }
    Ok(prev)
}

pub(super) fn is_route_replaced_global_plugin(plugin: &DspPluginConfig) -> bool {
    plugin.plugin_type == "matrix"
        && (plugin
            .parameters
            .get("label")
            .and_then(|value| value.as_str())
            == Some("home_cinema_bass_management")
            || plugin
                .parameters
                .get("metadata")
                .and_then(|metadata| metadata.get("purpose"))
                .and_then(|value| value.as_str())
                == Some("home_cinema_bass_management"))
}

pub(super) fn plugin_stage(plugin: &DspPluginConfig) -> Option<&str> {
    plugin
        .parameters
        .get("room_eq_stage")
        .and_then(|value| value.as_str())
}

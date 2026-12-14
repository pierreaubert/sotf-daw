use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::plugin_speech_denoiser::SpeechDenoiserModel;
use sotf_plugins::{
    ParametricInPlacePluginAdapter, Plugin, SpeechDenoiserPlugin, SpeechDenoiserPluginParams,
};

pub(super) struct SpeechDenoiserFuzzer;

impl PluginFuzzer for SpeechDenoiserFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let supported_channels = channels.clamp(1, 2);
        let model = match rng.random_range(0..3) {
            0 => SpeechDenoiserModel::RnnoiseFull,
            1 => SpeechDenoiserModel::RnnoiseLegacyLq,
            _ => SpeechDenoiserModel::RnnoiseLegacySh,
        };

        let params = SpeechDenoiserPluginParams {
            deep_filter: None,
            enabled: rng.random_bool(0.9),
            strength: rng.random_range(0.0..1.0),
            model,
        };

        let desc = format!(
            "ch={supported_channels} enabled={} strength={:.2} model={:?}",
            params.enabled, params.strength, params.model
        );

        let plugin = SpeechDenoiserPlugin::try_from_params(supported_channels, params)
            .expect("Failed to create SpeechDenoiserPlugin");
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

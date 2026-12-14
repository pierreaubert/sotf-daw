use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::{
    ParametricInPlacePluginAdapter, Plugin, TransientShaperPlugin, TransientShaperPluginParams,
};

pub(super) struct TransientShaperFuzzer;

impl PluginFuzzer for TransientShaperFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let params = TransientShaperPluginParams {
            attack: rng.random_range(-100.0..100.0),
            sustain: rng.random_range(-100.0..100.0),
            sensitivity_db: rng.random_range(-12.0..12.0),
            output_gain_db: rng.random_range(-12.0..12.0),
            mix: rng.random_range(0.0..1.0),
        };

        let desc = format!(
            "attack={:.1}% sustain={:.1}% sens={:.1}dB out={:.1}dB mix={:.2}",
            params.attack, params.sustain, params.sensitivity_db, params.output_gain_db, params.mix
        );

        let plugin = TransientShaperPlugin::try_from_params(channels, params)
            .expect("Failed to create TransientShaperPlugin");
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

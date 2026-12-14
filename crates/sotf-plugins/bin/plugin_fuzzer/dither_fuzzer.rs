use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::{DitherPlugin, DitherPluginParams, ParametricInPlacePluginAdapter, Plugin};

pub(super) struct DitherFuzzer;

impl PluginFuzzer for DitherFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let params = DitherPluginParams {
            bit_depth: rng.random_range(0..=2),
            noise_shaping: rng.random_bool(0.5),
            dither_type: rng.random_range(0..=2),
            seed: rng.random_range(0..=1_000_000),
        };

        let desc = format!(
            "depth_idx={} shaping={} type_idx={} seed={}",
            params.bit_depth, params.noise_shaping, params.dither_type, params.seed
        );

        let plugin = DitherPlugin::from_params(channels, params);
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

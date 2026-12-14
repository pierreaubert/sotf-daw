use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugin_ambisonics::{AmbisonicsDecoderConfig, AmbisonicsDecoderPlugin};
use sotf_plugins::Plugin;

const NAMED_LAYOUTS: &[&str] = &[
    "5.1", "7.1", "5.1.2", "5.1.4", "7.1.2", "7.1.4", "9.1.4", "9.1.6",
];
const ALGORITHMS: &[&str] = &["mode_matching", "allrad"];

pub(super) struct AmbisonicsFuzzer;

impl PluginFuzzer for AmbisonicsFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        // Match requested channels if it is an exact HOA channel count (order+1)^2,
        // otherwise pick a random low order (1..=3 -> 4, 9, or 16 channels).
        let order = (1..=7)
            .find(|&o| (o + 1) * (o + 1) == channels)
            .unwrap_or_else(|| rng.random_range(1..=3));

        let target_layout = NAMED_LAYOUTS[rng.random_range(0..NAMED_LAYOUTS.len())].to_string();
        let algorithm = ALGORITHMS[rng.random_range(0..ALGORITHMS.len())].to_string();
        let max_re_weighting = rng.random_bool(0.5);
        let dual_band = rng.random_bool(0.5);

        let config = AmbisonicsDecoderConfig {
            order,
            target_layout: target_layout.clone(),
            max_re_weighting,
            dual_band,
            algorithm: algorithm.clone(),
        };

        let desc = format!(
            "order={order} layout={target_layout} algo={algorithm} max_re={max_re_weighting} dual_band={dual_band}"
        );

        let plugin = AmbisonicsDecoderPlugin::new(&config)
            .expect("Failed to create AmbisonicsDecoderPlugin");
        (Box::new(plugin), desc)
    }
}

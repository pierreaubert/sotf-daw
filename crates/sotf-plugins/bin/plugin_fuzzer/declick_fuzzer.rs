use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::{DeclickPlugin, DeclickPluginParams, ParametricInPlacePluginAdapter, Plugin};

pub(super) struct DeclickFuzzer {
    pub(super) sample_rate: u32,
}

impl PluginFuzzer for DeclickFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let max_crossover = (self.sample_rate as f32 * 0.4).clamp(200.0, 12_000.0);
        let params = DeclickPluginParams {
            enabled: rng.random_bool(0.9),
            sensitivity: rng.random_range(1.0..100.0),
            link_channels: rng.random_bool(0.5),
            mode: rng.random_range(0..=1),
            bands: rng.random_range(0..=2),
            crossover_hz: rng.random_range(80.0..max_crossover),
            frequency_skew: rng.random_range(-1.0..1.0),
            repair_width: rng.random_range(0..=8),
            audition_residual: rng.random_bool(0.2),
        };

        let desc = format!(
            "enabled={} sens={:.1} link={} mode={} bands={} xover={:.0}Hz width={}",
            params.enabled,
            params.sensitivity,
            params.link_channels,
            params.mode,
            params.bands,
            params.crossover_hz,
            params.repair_width
        );

        let plugin = DeclickPlugin::from_params(channels, f64::from(self.sample_rate), params)
            .expect("Failed to create DeclickPlugin");
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::{AecPlugin, AecPluginParams, Plugin};

pub(super) struct AecFuzzer {
    pub(super) sample_rate: u32,
}

impl PluginFuzzer for AecFuzzer {
    fn create_plugin(&self, _channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let params = AecPluginParams {
            echo_tail_ms: rng.random_range(50.0..500.0),
            step_size: rng.random_range(0.1..0.9),
            post_filter_enabled: rng.random_bool(0.5),
            residual_suppression: None,
        };

        let desc = format!(
            "tail={:.1}ms step={:.2} post_filter={}",
            params.echo_tail_ms, params.step_size, params.post_filter_enabled
        );

        let plugin = AecPlugin::from_params(f64::from(self.sample_rate), params)
            .expect("Failed to create AecPlugin");
        (Box::new(plugin), desc)
    }
}

use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::param_specs::de_esser::{MODES, SPLIT_TOPOLOGIES};
use sotf_plugins::{DeEsserPlugin, DeEsserPluginParams, ParametricInPlacePluginAdapter, Plugin};

pub(super) struct DeEsserFuzzer {
    pub(super) sample_rate: u32,
}

impl PluginFuzzer for DeEsserFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let max_freq = (self.sample_rate as f32 * 0.4).clamp(2_500.0, 16_000.0);
        let mode = MODES[rng.random_range(0..MODES.len())].to_string();
        let split_topology =
            SPLIT_TOPOLOGIES[rng.random_range(0..SPLIT_TOPOLOGIES.len())].to_string();

        let params = DeEsserPluginParams {
            frequency: rng.random_range(2_000.0..max_freq),
            q: rng.random_range(0.5..5.0),
            threshold: rng.random_range(-60.0..0.0),
            ratio: rng.random_range(1.0..20.0),
            attack_ms: rng.random_range(0.1..10.0),
            release_ms: rng.random_range(5.0..200.0),
            mode,
            mix: rng.random_range(0.0..1.0),
            range_db: rng.random_range(0.0..60.0),
            stereo_link: rng.random_range(0.0..1.0),
            lookahead_ms: rng.random_range(0.0..20.0),
            split_topology,
            ms_mode: channels == 2 && rng.random_bool(0.5),
            sidechain_external: false,
        };

        let desc = format!(
            "freq={:.0}Hz q={:.2} thresh={:.1}dB ratio={:.1} mode={} topo={} ms={}",
            params.frequency,
            params.q,
            params.threshold,
            params.ratio,
            params.mode,
            params.split_topology,
            params.ms_mode
        );

        let plugin = DeEsserPlugin::try_from_params_at_sample_rate(
            channels,
            params,
            f64::from(self.sample_rate),
        )
        .expect("Failed to create DeEsserPlugin");
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

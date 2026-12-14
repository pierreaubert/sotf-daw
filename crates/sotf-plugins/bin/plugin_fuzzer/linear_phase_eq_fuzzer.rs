use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::plugin_linear_phase_eq::{
    BandConfig, LinearPhaseEqBandPlacement, LinearPhaseEqDynamicPlugin,
};
use sotf_plugins::{LinearPhaseEqPluginParams, Plugin};

const FILTER_TYPES: &[&str] = &["Peak", "Lowshelf", "Highshelf", "Lowpass", "Highpass"];

pub(super) struct LinearPhaseEqFuzzer {
    pub(super) sample_rate: u32,
}

impl PluginFuzzer for LinearPhaseEqFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let max_freq = (f64::from(self.sample_rate) * 0.4).clamp(500.0, 18_000.0);
        let num_filters = rng.random_range(1..=5);
        let fir_length_index = rng.random_range(0..=2); // 1024, 2048, or 4096 taps
        let phase_mode_index = rng.random_range(0..=1); // Linear or Minimum
        let placements = [
            None,
            Some(LinearPhaseEqBandPlacement::Stereo),
            Some(LinearPhaseEqBandPlacement::Left),
            Some(LinearPhaseEqBandPlacement::Right),
            Some(LinearPhaseEqBandPlacement::Mid),
            Some(LinearPhaseEqBandPlacement::Side),
        ];

        let filters: Vec<BandConfig> = (0..num_filters)
            .map(|_| {
                let placement = if channels == 2 && rng.random_bool(0.3) {
                    placements[rng.random_range(0..placements.len())]
                } else {
                    None
                };
                BandConfig {
                    filter_type: FILTER_TYPES[rng.random_range(0..FILTER_TYPES.len())].to_string(),
                    frequency: rng.random_range(40.0..max_freq),
                    q: rng.random_range(0.5..5.0),
                    gain_db: rng.random_range(-18.0..18.0),
                    active: rng.random_bool(0.85),
                    placement,
                }
            })
            .collect();

        let params = LinearPhaseEqPluginParams {
            num_filters,
            fir_length_index,
            phase_mode_index,
            auto_gain: rng.random_bool(0.5),
            accuracy_mode: false,
            mix: rng.random_range(0.0..1.0),
            filters,
            stereo_pairs: None,
        };

        let desc = format!(
            "filters={} fir_idx={} phase_idx={} auto_gain={} mix={:.2}",
            params.num_filters,
            params.fir_length_index,
            params.phase_mode_index,
            params.auto_gain,
            params.mix
        );

        let plugin =
            LinearPhaseEqDynamicPlugin::from_params(channels, f64::from(self.sample_rate), params)
                .expect("Failed to create LinearPhaseEqDynamicPlugin");
        (Box::new(plugin), desc)
    }
}

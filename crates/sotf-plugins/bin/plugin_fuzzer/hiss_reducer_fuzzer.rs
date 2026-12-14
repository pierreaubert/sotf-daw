use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::{
    HissReducerPlugin, HissReducerPluginParams, ParametricInPlacePluginAdapter, Plugin,
};

pub(super) struct HissReducerFuzzer {
    pub(super) sample_rate: u32,
}

impl PluginFuzzer for HissReducerFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let max_freq = (self.sample_rate as f32 * 0.4).clamp(1_500.0, 16_000.0);
        let params = HissReducerPluginParams {
            interval_review: None,
            enabled: rng.random_bool(0.9),
            threshold_db: rng.random_range(-60.0..-10.0),
            frequency_hz: rng.random_range(1_000.0..max_freq),
            strength: rng.random_range(0.0..1.0),
            spectral_mode: rng.random_bool(0.5),
            use_captured_profile: false,
            curve_low: rng.random_range(0.0..1.0),
            curve_mid: rng.random_range(0.0..1.0),
            curve_high: rng.random_range(0.0..1.0),
            link_mode: rng.random_range(0..=1),
            transient_guard: rng.random_bool(0.5),
            captured_profile: None,
        };

        let desc = format!(
            "enabled={} thresh={:.1}dB freq={:.0}Hz strength={:.2} spectral={} link={} guard={}",
            params.enabled,
            params.threshold_db,
            params.frequency_hz,
            params.strength,
            params.spectral_mode,
            params.link_mode,
            params.transient_guard
        );

        let plugin = HissReducerPlugin::try_from_params_at_sample_rate(
            channels,
            f64::from(self.sample_rate),
            params,
        )
        .expect("Failed to create HissReducerPlugin");
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

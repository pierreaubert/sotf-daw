use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::param_specs::saturation::{MODES, OVERSAMPLING_OPTIONS};
use sotf_plugins::{ParametricInPlacePluginAdapter, Plugin, SaturationPlugin, SaturationPluginParams};

pub(super) struct SaturationFuzzer;

impl PluginFuzzer for SaturationFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let mode = MODES[rng.random_range(0..MODES.len())].to_string();
        let oversampling =
            OVERSAMPLING_OPTIONS[rng.random_range(0..OVERSAMPLING_OPTIONS.len())].to_string();

        let params = SaturationPluginParams {
            mode,
            drive: rng.random_range(1.0..20.0),
            tone: rng.random_range(1.0..3.0),
            exciter_freq: rng.random_range(500.0..10_000.0),
            oversampling,
            output_gain_db: rng.random_range(-12.0..12.0),
            mix: rng.random_range(0.0..1.0),
            dynamic_amount: rng.random_range(0.0..1.0),
            dynamic_attack_ms: rng.random_range(0.1..100.0),
            dynamic_release_ms: rng.random_range(1.0..500.0),
            dc_blocker_enabled: rng.random_bool(0.8),
            use_adaa: rng.random_bool(0.5),
        };

        let desc = format!(
            "mode={} drive={:.1} tone={:.2} os={} out={:.1}dB mix={:.2} adaa={}",
            params.mode,
            params.drive,
            params.tone,
            params.oversampling,
            params.output_gain_db,
            params.mix,
            params.use_adaa
        );

        let plugin = SaturationPlugin::try_from_params(channels, params)
            .expect("Failed to create SaturationPlugin");
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

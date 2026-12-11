use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::{
    BandCompressorParams, MultibandCompressorPlugin, MultibandCompressorPluginParams,
    ParametricInPlacePluginAdapter, Plugin,
};

pub(super) struct CompressorFuzzer;

impl PluginFuzzer for CompressorFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let threshold_db = rng.random_range(-60.0..0.0);
        let ratio = rng.random_range(1.0..20.0);
        let attack_ms = rng.random_range(0.1..100.0);
        let release_ms = rng.random_range(10.0..1000.0);
        let knee_db = rng.random_range(0.0..20.0);
        let makeup_gain_db = rng.random_range(-24.0..24.0);
        let mix = rng.random_range(0.0..1.0);
        let auto_makeup = rng.random_bool(0.5);
        let link_channels = rng.random_bool(0.5);
        let sidechain_hpf_hz = rng.random_range(0.0..200.0);

        let params = MultibandCompressorPluginParams {
            num_bands: 1,
            threshold_db,
            ratio,
            attack_ms,
            release_ms,
            knee_db,
            mix,
            link_channels,
            bands: vec![BandCompressorParams {
                makeup_gain_db,
                auto_makeup,
                measured_auto_makeup: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        let plugin = MultibandCompressorPlugin::from_params(channels, params);

        let desc = format!(
            "threshold={threshold_db:.1}dB ratio={ratio:.2}:1 attack={attack_ms:.1}ms release={release_ms:.0}ms knee={knee_db:.1}dB makeup={makeup_gain_db:.1}dB mix={mix:.2} auto_makeup={auto_makeup} link={link_channels} sc_hpf={sidechain_hpf_hz:.0}Hz"
        );

        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

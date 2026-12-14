use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::{
    ParametricInPlacePluginAdapter, Plugin, SpectralCompressorPlugin,
    SpectralCompressorPluginParams,
};

pub(super) struct SpectralCompressorFuzzer;

impl PluginFuzzer for SpectralCompressorFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let params = SpectralCompressorPluginParams {
            fft_size_index: rng.random_range(0..=2),
            threshold_db: rng.random_range(-60.0..0.0),
            ratio: rng.random_range(1.0..20.0),
            attack_ms: rng.random_range(0.1..100.0),
            release_ms: rng.random_range(10.0..1000.0),
            knee_db: rng.random_range(0.0..20.0),
            spectral_smoothing: rng.random_range(0.0..1.0),
            mix: rng.random_range(0.0..1.0),
            target_mode: rng.random_range(0..=2),
            delta_listen: rng.random_bool(0.2),
            adaptive_threshold: rng.random_bool(0.5),
            adaptive_offset_db: rng.random_range(-20.0..20.0),
            channel_link: rng.random_range(0.0..1.0),
        };

        let desc = format!(
            "fft_idx={} thresh={:.1}dB ratio={:.1} smooth={:.2} target={} adaptive={} link={:.2}",
            params.fft_size_index,
            params.threshold_db,
            params.ratio,
            params.spectral_smoothing,
            params.target_mode,
            params.adaptive_threshold,
            params.channel_link
        );

        let plugin = SpectralCompressorPlugin::try_from_params(channels, params)
            .expect("Failed to create SpectralCompressorPlugin");
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

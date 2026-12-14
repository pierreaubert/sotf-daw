use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::{
    ParametricInPlacePluginAdapter, Plugin, StereoImagerPlugin, StereoImagerPluginParams,
};

pub(super) struct StereoImagerFuzzer;

impl PluginFuzzer for StereoImagerFuzzer {
    fn create_plugin(&self, _channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        // StereoImager requires stereo (2 channels).
        let low_mid_freq = rng.random_range(80.0..900.0);
        let mid_high_freq = rng.random_range(1_100.0..10_000.0);

        let params = StereoImagerPluginParams {
            width: rng.random_range(0.0..2.0),
            low_mid_freq,
            mid_high_freq,
            low_width: rng.random_range(0.0..2.0),
            mid_width: rng.random_range(0.0..2.0),
            high_width: rng.random_range(0.0..2.0),
            mono_bass: rng.random_bool(0.5),
            mix: rng.random_range(0.0..1.0),
        };

        let desc = format!(
            "width={:.2} xover={:.0}/{:.0}Hz bands={:.2}/{:.2}/{:.2} mono_bass={} mix={:.2}",
            params.width,
            params.low_mid_freq,
            params.mid_high_freq,
            params.low_width,
            params.mid_width,
            params.high_width,
            params.mono_bass,
            params.mix
        );

        let plugin = StereoImagerPlugin::try_from_params(2, params)
            .expect("Failed to create StereoImagerPlugin");
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

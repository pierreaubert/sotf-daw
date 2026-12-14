use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::param_specs::dynamic_eq::{DynEqPlacement, DynEqShape};
use sotf_plugins::{
    DynEqBandParams, DynamicEqPlugin, DynamicEqPluginParams, ParametricInPlacePluginAdapter, Plugin,
};

pub(super) struct DynamicEqFuzzer {
    pub(super) sample_rate: u32,
}

impl PluginFuzzer for DynamicEqFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let max_freq = (self.sample_rate as f32 * 0.4).clamp(500.0, 18_000.0);
        let num_bands = rng.random_range(1..=6);
        let shapes = [
            DynEqShape::Peak,
            DynEqShape::LowShelf,
            DynEqShape::HighShelf,
            DynEqShape::Tilt,
        ];
        let placements = [
            DynEqPlacement::Stereo,
            DynEqPlacement::Left,
            DynEqPlacement::Right,
            DynEqPlacement::Mid,
            DynEqPlacement::Side,
        ];

        let bands: Vec<DynEqBandParams> = (0..num_bands)
            .map(|_| {
                let placement = if channels == 2 {
                    placements[rng.random_range(0..placements.len())]
                } else {
                    DynEqPlacement::Stereo
                };
                DynEqBandParams {
                    shape: shapes[rng.random_range(0..shapes.len())],
                    placement,
                    shelf_slope: rng.random_range(0.1..1.0),
                    frequency: rng.random_range(40.0..max_freq),
                    q: rng.random_range(0.3..8.0),
                    gain: rng.random_range(-18.0..18.0),
                    band_threshold: rng.random_range(-60.0..0.0),
                    band_ratio: rng.random_range(1.0..12.0),
                    active: rng.random_bool(0.85),
                    solo: false,
                }
            })
            .collect();

        let params = DynamicEqPluginParams {
            num_bands,
            threshold: rng.random_range(-60.0..0.0),
            ratio: rng.random_range(1.0..20.0),
            attack_ms: rng.random_range(0.1..100.0),
            release_ms: rng.random_range(10.0..1000.0),
            knee: rng.random_range(0.0..20.0),
            link_channels: rng.random_bool(0.5),
            mix: rng.random_range(0.0..1.0),
            bands,
            stereo_pairs: None,
        };

        let desc = format!(
            "bands={} thresh={:.1}dB ratio={:.1} attack={:.1}ms release={:.0}ms mix={:.2}",
            params.num_bands,
            params.threshold,
            params.ratio,
            params.attack_ms,
            params.release_ms,
            params.mix
        );

        let plugin = DynamicEqPlugin::try_from_params_at_sample_rate(
            channels,
            params,
            f64::from(self.sample_rate),
        )
        .expect("Failed to create DynamicEqPlugin");
        (Box::new(ParametricInPlacePluginAdapter::new(plugin)), desc)
    }
}

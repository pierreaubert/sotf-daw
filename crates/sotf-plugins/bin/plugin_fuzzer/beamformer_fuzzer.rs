use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::plugin_beamformer::mvdr::MAX_MICS;
use sotf_plugins::{BeamformerPlugin, BeamformerPluginParams, Plugin};

pub(super) struct BeamformerFuzzer {
    pub(super) sample_rate: u32,
}

impl PluginFuzzer for BeamformerFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let num_mics = channels.clamp(2, MAX_MICS);
        let params = BeamformerPluginParams {
            num_mics,
            mic_spacing_cm: rng.random_range(1.0..50.0),
            steer_angle_deg: rng.random_range(-180.0..180.0),
            beamformer_type: rng.random_range(0..=2),
        };

        let desc = format!(
            "mics={} spacing={:.1}cm angle={:.1}deg type={}",
            params.num_mics, params.mic_spacing_cm, params.steer_angle_deg, params.beamformer_type
        );

        let plugin = BeamformerPlugin::from_params(f64::from(self.sample_rate), params)
            .expect("Failed to create BeamformerPlugin");
        (Box::new(plugin), desc)
    }
}

use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::param_specs::aae::{ROOM_PRESETS, SPEAKER_CONFIGS};
use sotf_plugins::{AaePlugin, AaePluginParams, Plugin};

pub(super) struct AaeFuzzer;

impl PluginFuzzer for AaeFuzzer {
    fn create_plugin(&self, _channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let speaker_config =
            SPEAKER_CONFIGS[rng.random_range(0..SPEAKER_CONFIGS.len())].to_string();
        let room_preset = ROOM_PRESETS[rng.random_range(0..ROOM_PRESETS.len())].to_string();

        let params = AaePluginParams {
            speaker_config: speaker_config.clone(),
            room_size: rng.random_range(0.2..3.0),
            rt60: rng.random_range(0.3..6.0),
            bass_ratio: rng.random_range(0.8..2.0),
            treble_ratio: rng.random_range(0.2..1.0),
            pre_delay_ms: rng.random_range(0.0..100.0),
            room_preset: room_preset.clone(),
            dry_level: rng.random_range(0.0..1.0),
            er_level: rng.random_range(0.0..1.0),
            late_level: rng.random_range(0.0..1.0),
            lfe_level: rng.random_range(0.0..1.0),
            mod_depth: rng.random_range(0.0..1.0),
            er_mod_depth: rng.random_range(0.0..1.0),
            input_diffusion: rng.random_range(0.0..1.0),
            envelopment: rng.random_range(0.0..1.0),
            height_amount: rng.random_range(0.0..1.0),
            content_aware: rng.random_bool(0.5),
            dialogue_attenuation_db: rng.random_range(0.0..12.0),
            safety_limit_db: rng.random_range(0.0..12.0),
            auto_gain_enabled: rng.random_bool(0.5),
            auto_gain_max_db: rng.random_range(0.0..24.0),
            auto_gain_smoothing_ms: rng.random_range(10.0..500.0),
            bypass: false,
            solo_early: false,
            solo_late: false,
        };

        let desc = format!(
            "config={speaker_config} preset={room_preset} size={:.2} rt60={:.2}s dry={:.2} er={:.2} late={:.2}",
            params.room_size, params.rt60, params.dry_level, params.er_level, params.late_level
        );

        let plugin = AaePlugin::try_from_params(params).expect("Failed to create AaePlugin");
        (Box::new(plugin), desc)
    }
}

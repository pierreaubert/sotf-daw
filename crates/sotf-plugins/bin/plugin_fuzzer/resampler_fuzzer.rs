use super::PluginFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::plugin_resampler::ResamplerQuality;
use sotf_plugins::{Plugin, ResamplerPlugin};

const OUTPUT_RATES: &[u32] = &[44_100, 48_000, 88_200, 96_000];
const CHUNK_SIZES: &[usize] = &[256, 512, 1024];

pub(super) struct ResamplerFuzzer {
    pub(super) sample_rate: u32,
}

impl PluginFuzzer for ResamplerFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let output_sample_rate = OUTPUT_RATES[rng.random_range(0..OUTPUT_RATES.len())];
        let chunk_size = CHUNK_SIZES[rng.random_range(0..CHUNK_SIZES.len())];
        let quality = match rng.random_range(0..3) {
            0 => ResamplerQuality::Fast,
            1 => ResamplerQuality::Medium,
            _ => ResamplerQuality::High,
        };

        let desc = format!(
            "in_sr={} out_sr={} chunk={} quality={quality:?}",
            self.sample_rate, output_sample_rate, chunk_size
        );

        let plugin = ResamplerPlugin::with_quality(
            channels,
            self.sample_rate,
            output_sample_rate,
            chunk_size,
            quality,
        )
        .expect("Failed to create ResamplerPlugin");
        (Box::new(plugin), desc)
    }
}

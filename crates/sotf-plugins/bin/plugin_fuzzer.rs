use clap::Parser;
use rand::rngs::StdRng;
use sotf_plugins::Plugin;

#[path = "plugin_fuzzer/aae_fuzzer.rs"]
mod aae_fuzzer;
#[path = "plugin_fuzzer/abcompare_fuzzer.rs"]
mod abcompare_fuzzer;
#[path = "plugin_fuzzer/abnormality_report.rs"]
mod abnormality_report;
#[path = "plugin_fuzzer/aec_fuzzer.rs"]
mod aec_fuzzer;
#[path = "plugin_fuzzer/ambisonics_fuzzer.rs"]
mod ambisonics_fuzzer;
#[path = "plugin_fuzzer/analog_compressor_fuzzer.rs"]
mod analog_compressor_fuzzer;
#[path = "plugin_fuzzer/analog_eq_fuzzer.rs"]
mod analog_eq_fuzzer;
#[path = "plugin_fuzzer/analog_limiter_fuzzer.rs"]
mod analog_limiter_fuzzer;
#[path = "plugin_fuzzer/band_merge_fuzzer.rs"]
mod band_merge_fuzzer;
#[path = "plugin_fuzzer/band_split_fuzzer.rs"]
mod band_split_fuzzer;
#[path = "plugin_fuzzer/beamformer_fuzzer.rs"]
mod beamformer_fuzzer;
#[path = "plugin_fuzzer/binaural_fuzzer.rs"]
mod binaural_fuzzer;
#[path = "plugin_fuzzer/channel_mute_solo_fuzzer.rs"]
mod channel_mute_solo_fuzzer;
#[path = "plugin_fuzzer/compressor_fuzzer.rs"]
mod compressor_fuzzer;
#[path = "plugin_fuzzer/convolution_fuzzer.rs"]
mod convolution_fuzzer;
#[path = "plugin_fuzzer/crossfeed_fuzzer.rs"]
mod crossfeed_fuzzer;
#[path = "plugin_fuzzer/crossover_fuzzer.rs"]
mod crossover_fuzzer;
#[path = "plugin_fuzzer/de_esser_fuzzer.rs"]
mod de_esser_fuzzer;
#[path = "plugin_fuzzer/declick_fuzzer.rs"]
mod declick_fuzzer;
#[path = "plugin_fuzzer/delay_fuzzer.rs"]
mod delay_fuzzer;
#[path = "plugin_fuzzer/denoiser_fuzzer.rs"]
mod denoiser_fuzzer;
#[path = "plugin_fuzzer/dither_fuzzer.rs"]
mod dither_fuzzer;
#[path = "plugin_fuzzer/downmix_fuzzer.rs"]
mod downmix_fuzzer;
#[path = "plugin_fuzzer/dynamic_eq_fuzzer.rs"]
mod dynamic_eq_fuzzer;
#[path = "plugin_fuzzer/eq_fuzzer.rs"]
mod eq_fuzzer;
#[path = "plugin_fuzzer/expander_fuzzer.rs"]
mod expander_fuzzer;
#[path = "plugin_fuzzer/fletcher_munson_fuzzer.rs"]
mod fletcher_munson_fuzzer;
#[path = "plugin_fuzzer/gain_fuzzer.rs"]
mod gain_fuzzer;
#[path = "plugin_fuzzer/gate_fuzzer.rs"]
mod gate_fuzzer;
#[path = "plugin_fuzzer/hiss_reducer_fuzzer.rs"]
mod hiss_reducer_fuzzer;
#[path = "plugin_fuzzer/limiter_fuzzer.rs"]
mod limiter_fuzzer;
#[path = "plugin_fuzzer/linear_phase_eq_fuzzer.rs"]
mod linear_phase_eq_fuzzer;
#[path = "plugin_fuzzer/loudness_compensation_fuzzer.rs"]
mod loudness_compensation_fuzzer;
#[path = "plugin_fuzzer/loudness_monitor_fuzzer.rs"]
mod loudness_monitor_fuzzer;
#[path = "plugin_fuzzer/matrix_fuzzer.rs"]
mod matrix_fuzzer;
#[path = "plugin_fuzzer/misc.rs"]
mod misc;
#[path = "plugin_fuzzer/mono_to_stereo_fuzzer.rs"]
mod mono_to_stereo_fuzzer;
#[path = "plugin_fuzzer/multiband_compressor_fuzzer.rs"]
mod multiband_compressor_fuzzer;
#[path = "plugin_fuzzer/multiband_expander_fuzzer.rs"]
mod multiband_expander_fuzzer;
#[path = "plugin_fuzzer/pnd_fuzzer.rs"]
mod pnd_fuzzer;
#[path = "plugin_fuzzer/resampler_fuzzer.rs"]
mod resampler_fuzzer;
#[path = "plugin_fuzzer/saturation_fuzzer.rs"]
mod saturation_fuzzer;
#[path = "plugin_fuzzer/spectral_compressor_fuzzer.rs"]
mod spectral_compressor_fuzzer;
#[path = "plugin_fuzzer/spectrum_analyzer_fuzzer.rs"]
mod spectrum_analyzer_fuzzer;
#[path = "plugin_fuzzer/speech_denoiser_fuzzer.rs"]
mod speech_denoiser_fuzzer;
#[path = "plugin_fuzzer/stereo_imager_fuzzer.rs"]
mod stereo_imager_fuzzer;
#[path = "plugin_fuzzer/transient_shaper_fuzzer.rs"]
mod transient_shaper_fuzzer;
#[path = "plugin_fuzzer/types.rs"]
mod types;
#[path = "plugin_fuzzer/upmixer_fuzzer.rs"]
mod upmixer_fuzzer;
#[path = "plugin_fuzzer/xtc_fuzzer.rs"]
mod xtc_fuzzer;

use abnormality_report::run_fuzzer;
use types::Args;

trait PluginFuzzer {
    /// Create a plugin with random parameters and return both the plugin and a description
    /// of the actual parameters used for debugging.
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String);
}

fn main() {
    let args = Args::parse();

    if let Err(e) = run_fuzzer(args) {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::abcompare_fuzzer::{ALL_FUZZER_NAMES, get_fuzzer};
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use sotf_plugins::ProcessContext;

    #[test]
    fn all_fuzzers_create_and_process_finite() {
        const SAMPLE_RATE: u32 = 48_000;
        const NUM_FRAMES: usize = 1024;

        let mut rng = StdRng::seed_from_u64(0x507F_F022);
        let ctx = ProcessContext::new(f64::from(SAMPLE_RATE), NUM_FRAMES);

        for &name in ALL_FUZZER_NAMES {
            let fuzzer = get_fuzzer(name, SAMPLE_RATE)
                .unwrap_or_else(|e| panic!("get_fuzzer({name:?}) failed: {e}"));
            let (mut plugin, desc) = fuzzer.create_plugin(2, &mut rng);
            plugin
                .initialize(f64::from(SAMPLE_RATE))
                .unwrap_or_else(|e| panic!("initialize({name}) [{desc}] failed: {e}"));

            let in_ch = plugin.input_channels();
            let out_ch = plugin.output_channels();
            let out_frames = plugin.output_frames_for_input(NUM_FRAMES);

            let mut input = vec![0.0_f32; NUM_FRAMES * in_ch];
            for frame in 0..NUM_FRAMES {
                let t = frame as f32 / SAMPLE_RATE as f32;
                let sine = (std::f32::consts::TAU * 440.0 * t).sin() * 0.25;
                let hf = (std::f32::consts::TAU * 6000.0 * t).sin() * 0.1;
                for ch in 0..in_ch {
                    let phase_offset = (ch as f32) * 0.03;
                    input[frame * in_ch + ch] = sine + hf * (1.0 + phase_offset);
                }
            }

            let mut output = vec![0.0_f32; out_frames * out_ch];
            let produced = plugin
                .process(&input, &mut output, &ctx)
                .unwrap_or_else(|e| panic!("process({name}) [{desc}] failed: {e}"));
            assert!(
                produced <= out_frames,
                "{name} [{desc}] returned {produced} > {out_frames} frames"
            );
            assert!(
                output[..produced * out_ch].iter().all(|s| s.is_finite()),
                "{name} [{desc}] produced non-finite output"
            );
        }
    }
}

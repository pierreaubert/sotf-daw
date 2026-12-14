use super::PluginFuzzer;
use super::aae_fuzzer::AaeFuzzer;
use super::aec_fuzzer::AecFuzzer;
use super::ambisonics_fuzzer::AmbisonicsFuzzer;
use super::analog_compressor_fuzzer::AnalogCompressorFuzzer;
use super::analog_eq_fuzzer::AnalogEqFuzzer;
use super::analog_limiter_fuzzer::AnalogLimiterFuzzer;
use super::band_merge_fuzzer::BandMergeFuzzer;
use super::band_split_fuzzer::BandSplitFuzzer;
use super::beamformer_fuzzer::BeamformerFuzzer;
use super::binaural_fuzzer::BinauralFuzzer;
use super::channel_mute_solo_fuzzer::ChannelMuteSoloFuzzer;
use super::compressor_fuzzer::CompressorFuzzer;
use super::convolution_fuzzer::ConvolutionFuzzer;
use super::crossfeed_fuzzer::CrossfeedFuzzer;
use super::crossover_fuzzer::CrossoverFuzzer;
use super::de_esser_fuzzer::DeEsserFuzzer;
use super::declick_fuzzer::DeclickFuzzer;
use super::delay_fuzzer::DelayFuzzer;
use super::denoiser_fuzzer::DenoiserFuzzer;
use super::dither_fuzzer::DitherFuzzer;
use super::downmix_fuzzer::DownmixFuzzer;
use super::dynamic_eq_fuzzer::DynamicEqFuzzer;
use super::eq_fuzzer::EqFuzzer;
use super::expander_fuzzer::ExpanderFuzzer;
use super::fletcher_munson_fuzzer::FletcherMunsonFuzzer;
use super::gain_fuzzer::GainFuzzer;
use super::gate_fuzzer::GateFuzzer;
use super::hiss_reducer_fuzzer::HissReducerFuzzer;
use super::limiter_fuzzer::LimiterFuzzer;
use super::linear_phase_eq_fuzzer::LinearPhaseEqFuzzer;
use super::loudness_compensation_fuzzer::LoudnessCompensationFuzzer;
use super::loudness_monitor_fuzzer::LoudnessMonitorFuzzer;
use super::matrix_fuzzer::MatrixFuzzer;
use super::mono_to_stereo_fuzzer::MonoToStereoFuzzer;
use super::multiband_compressor_fuzzer::MultibandCompressorFuzzer;
use super::multiband_expander_fuzzer::MultibandExpanderFuzzer;
use super::pnd_fuzzer::PndFuzzer;
use super::resampler_fuzzer::ResamplerFuzzer;
use super::saturation_fuzzer::SaturationFuzzer;
use super::spectral_compressor_fuzzer::SpectralCompressorFuzzer;
use super::spectrum_analyzer_fuzzer::SpectrumAnalyzerFuzzer;
use super::speech_denoiser_fuzzer::SpeechDenoiserFuzzer;
use super::stereo_imager_fuzzer::StereoImagerFuzzer;
use super::transient_shaper_fuzzer::TransientShaperFuzzer;
use super::upmixer_fuzzer::UpmixerFuzzer;
use super::xtc_fuzzer::XtcFuzzer;
use rand::RngExt;
use rand::rngs::StdRng;
use sotf_plugins::{ABComparePlugin, ABComparePluginParams, Plugin};

#[cfg(test)]
pub(super) const ALL_FUZZER_NAMES: &[&str] = &[
    "aae",
    "ab_compare",
    "aec",
    "ambisonics",
    "analog_compressor",
    "analog_eq",
    "analog_limiter",
    "bandmerge",
    "bandsplit",
    "beamformer",
    "binaural",
    "channel_mute_solo",
    "compressor",
    "convolution",
    "crossfeed",
    "crossover",
    "de_esser",
    "declick",
    "delay",
    "denoiser",
    "dither",
    "downmix",
    "dynamic_eq",
    "eq",
    "expander",
    "fletcher_munson",
    "gain",
    "gate",
    "hiss_reducer",
    "limiter",
    "linear_phase_eq",
    "loudness_compensation",
    "loudness_monitor",
    "matrix",
    "mono_to_stereo",
    "multiband_compressor",
    "multiband_expander",
    "pnd",
    "resampler",
    "saturation",
    "spectral_compressor",
    "spectrum_analyzer",
    "speech_denoiser",
    "stereo_imager",
    "transient_shaper",
    "upmixer",
    "xtc",
];

pub(super) struct ABCompareFuzzer;

impl PluginFuzzer for ABCompareFuzzer {
    fn create_plugin(&self, channels: usize, rng: &mut StdRng) -> (Box<dyn Plugin>, String) {
        let selected_path = i32::from(!rng.random_bool(0.5));

        let params = ABComparePluginParams {
            selected_path,
            ..Default::default()
        };

        let plugin = ABComparePlugin::from_params(channels, params)
            .expect("Failed to create ABComparePlugin");

        let desc = format!("selected_path={selected_path}");

        (Box::new(plugin), desc)
    }
}

pub(super) fn get_fuzzer(
    plugin_name: &str,
    sample_rate: u32,
) -> Result<Box<dyn PluginFuzzer>, String> {
    match plugin_name.to_lowercase().as_str() {
        "gain" => Ok(Box::new(GainFuzzer)),
        "eq" => Ok(Box::new(EqFuzzer { sample_rate })),
        "compressor" | "comp" => Ok(Box::new(CompressorFuzzer)),
        "limiter" | "limit" => Ok(Box::new(LimiterFuzzer)),
        "analog_eq" | "analogeq" => Ok(Box::new(AnalogEqFuzzer)),
        "analog_limiter" | "analoglimiter" | "analoglimit" => Ok(Box::new(AnalogLimiterFuzzer)),
        "analog_compressor" | "analogcomp" | "analogcompressor" => {
            Ok(Box::new(AnalogCompressorFuzzer))
        }
        "gate" => Ok(Box::new(GateFuzzer)),
        "delay" => Ok(Box::new(DelayFuzzer)),
        "loudness" | "loudness_compensation" => Ok(Box::new(LoudnessCompensationFuzzer)),
        "crossover" | "xover" => Ok(Box::new(CrossoverFuzzer)),
        "upmixer" | "upmix" => Ok(Box::new(UpmixerFuzzer)),
        "expander" | "expand" => Ok(Box::new(ExpanderFuzzer)),
        "multiband_compressor" | "mbcomp" | "multiband_comp" => {
            Ok(Box::new(MultibandCompressorFuzzer))
        }
        "multiband_expander" | "mbexp" | "multiband_exp" => Ok(Box::new(MultibandExpanderFuzzer)),
        "matrix" => Ok(Box::new(MatrixFuzzer)),
        "channel_mute_solo" | "mute_solo" | "mutesolo" => Ok(Box::new(ChannelMuteSoloFuzzer)),
        "denoiser" | "denoise" => Ok(Box::new(DenoiserFuzzer)),
        "fletcher_munson" | "fletcher" => Ok(Box::new(FletcherMunsonFuzzer)),
        "spectrum" | "spectrum_analyzer" => Ok(Box::new(SpectrumAnalyzerFuzzer)),
        "xtc" => Ok(Box::new(XtcFuzzer { sample_rate })),
        "binaural" => Ok(Box::new(BinauralFuzzer {
            _sample_rate: sample_rate,
        })),
        "convolution" | "conv" => Ok(Box::new(ConvolutionFuzzer { sample_rate })),
        "bandsplit" | "band_split" => Ok(Box::new(BandSplitFuzzer)),
        "bandmerge" | "band_merge" => Ok(Box::new(BandMergeFuzzer)),
        "downmix" => Ok(Box::new(DownmixFuzzer)),
        "crossfeed" => Ok(Box::new(CrossfeedFuzzer)),
        "monotostereo" | "mono_to_stereo" => Ok(Box::new(MonoToStereoFuzzer)),
        "pnd" => Ok(Box::new(PndFuzzer)),
        "abcompare" | "ab_compare" => Ok(Box::new(ABCompareFuzzer)),
        "loudness_monitor" | "loudness_mon" => Ok(Box::new(LoudnessMonitorFuzzer)),
        "aae" => Ok(Box::new(AaeFuzzer)),
        "aec" => Ok(Box::new(AecFuzzer { sample_rate })),
        "ambisonics" | "ambisonics_decoder" => Ok(Box::new(AmbisonicsFuzzer)),
        "beamformer" => Ok(Box::new(BeamformerFuzzer { sample_rate })),
        "de_esser" | "deesser" => Ok(Box::new(DeEsserFuzzer { sample_rate })),
        "declick" => Ok(Box::new(DeclickFuzzer { sample_rate })),
        "dither" => Ok(Box::new(DitherFuzzer)),
        "dynamic_eq" | "dynamiceq" => Ok(Box::new(DynamicEqFuzzer { sample_rate })),
        "hiss_reducer" | "hiss" => Ok(Box::new(HissReducerFuzzer { sample_rate })),
        "linear_phase_eq" | "linearphaseeq" => Ok(Box::new(LinearPhaseEqFuzzer { sample_rate })),
        "resampler" | "resample" => Ok(Box::new(ResamplerFuzzer { sample_rate })),
        "saturation" | "saturator" => Ok(Box::new(SaturationFuzzer)),
        "spectral_compressor" | "spectral_comp" => Ok(Box::new(SpectralCompressorFuzzer)),
        "speech_denoiser" | "rnnoise" => Ok(Box::new(SpeechDenoiserFuzzer)),
        "stereo_imager" | "imager" => Ok(Box::new(StereoImagerFuzzer)),
        "transient_shaper" | "transient" => Ok(Box::new(TransientShaperFuzzer)),
        _ => Err(format!(
            "Unknown plugin type: {plugin_name}. Supported: aae, ab_compare, aec, ambisonics, analog_compressor, analog_eq, analog_limiter, bandmerge, bandsplit, beamformer, binaural, channel_mute_solo (mutesolo), compressor, convolution, crossfeed, crossover, de_esser, declick, delay, denoiser, dither, downmix, dynamic_eq, eq, expander, fletcher_munson (fletcher), gain, gate, hiss_reducer, limiter, linear_phase_eq, loudness_compensation, loudness_monitor, matrix, mono_to_stereo, multiband_compressor (mbcomp), multiband_expander (mbexp), pnd, resampler, saturation, spectral_compressor, spectrum_analyzer, speech_denoiser, stereo_imager, transient_shaper, upmixer, xtc"
        )),
    }
}

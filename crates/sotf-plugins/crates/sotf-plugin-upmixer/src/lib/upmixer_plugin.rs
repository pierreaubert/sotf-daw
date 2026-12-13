pub use super::config::*;
use super::drain::UpmixerDrain;
use super::frequency_domain;
use super::misc::hr_delay_buffer_len;
use super::misc::periodic_sqrt_hann_window;
use super::surround_processing::SurroundProcessor;
use super::types::UpmixerDiagnostics;
use super::types::control_stats;
use crate::params::{PARAMS as UP, SPEAKER_CONFIGS};
use math_audio_dsp::fast_math::fast_pow10;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use rustfft::num_complex::Complex;
use sotf_host::auto_gain::{AutoGainLoudnessType, AutoGainParams};
use sotf_host::multichannel_auto_gain::MultichannelAutoGain;
use sotf_host::param_bridge;
use sotf_host::parameters::{ParameterId, ParameterValue};
use sotf_host::plugin::{
    Plugin, PluginCompileMetadata, PluginCostClass, PluginDrainResult, PluginInfo, PluginResult,
    ProcessContext,
};
use sotf_host::simd::{enable_ftz_daz, flush_denormals_inplace};
use sotf_host::smoothing::Smoother;
use sotf_host::speaker_config::{ChannelLayout, SpeakerConfig, get_speaker_config};
use std::sync::Arc;

/// Smallest transform with a positive 50% overlap hop and valid WOLA geometry.
const MIN_FFT_SIZE: usize = 2;
const DEFERRED_STEP_FRAMES: usize = 32;
const DEFERRED_CHANNELS_PER_STEP: usize = 2;
const MIN_DEFERRED_HOP_FRAMES: usize = 256;

#[derive(Default)]
struct DeferredFft {
    active: bool,
    eager_for_small_callbacks: bool,
    until_next: usize,
    next_channel: usize,
    controls: Option<super::process::FftBlockControls>,
}

/// Stereo to multi-channel surround upmixer using FFT-based Direct/Ambient decomposition
pub(super) struct UpmixerCore {
    /// FFT size (must be power of 2)
    pub(super) fft_size: usize,
    /// Hop size for overlap-add (`fft_size` / 2 for 50% overlap)
    pub(super) hop_size: usize,
    /// Sample rate
    pub(super) sample_rate: f64,
    /// Speaker configuration
    pub(super) speaker_config: &'static SpeakerConfig,
    /// Number of output channels (dynamic based on config)
    pub(super) num_output_channels: usize,
    /// When true, output is binaural (2ch) instead of surround
    pub(super) binaural_preview: bool,
    pub(super) defer_surround_analysis: bool,
    /// Initial latency counter to ensure OLA buffer is primed before output
    pub(super) latency_filled: usize,
    /// Remaining leading silence frames needed to align output with `latency_samples()`.
    pub(super) startup_padding_remaining: usize,
    pub(super) cached_parameters: Vec<sotf_host::parameters::Parameter>,
}

pub(super) struct UpmixerFft {
    /// Scratch shared by the sequential main and high-resolution transforms.
    pub(super) scratch: Vec<Complex<f32>>,
    /// Forward FFT planner (low-resolution path)
    pub(super) fft_forward: Arc<dyn RealToComplex<f32>>,
    /// Inverse FFT planner (low-resolution path)
    pub(super) fft_inverse: Arc<dyn ComplexToReal<f32>>,
    /// High-resolution FFT size for direct-path enhancement
    pub(super) hr_fft_size: usize,
    /// High-resolution hop size (`hr_fft_size` / 2)
    pub(super) hr_fft_forward: Arc<dyn RealToComplex<f32>>,
    /// Inverse FFT planner (high-resolution path)
    pub(super) hr_fft_inverse: Arc<dyn ComplexToReal<f32>>,
}

impl UpmixerFft {
    /// Prepares enough scratch for every current FFT plan.
    pub(super) fn prepare_scratch(&mut self) {
        let required = [
            self.fft_forward.get_scratch_len(),
            self.fft_inverse.get_scratch_len(),
            self.hr_fft_forward.get_scratch_len(),
            self.hr_fft_inverse.get_scratch_len(),
        ]
        .into_iter()
        .max()
        .unwrap_or(0);
        self.scratch.resize(required, Complex::new(0.0, 0.0));
    }
}

pub(super) struct UpmixerGains {
    pub(super) clock_phase: usize,
    pub(super) pending_frames: usize,
    // Parameters
    /// Front direct gain (gainFS)
    pub(super) gain_front_direct: Smoother,
    /// Front ambient gain (gainFA)
    pub(super) gain_front_ambient: Smoother,
    /// Rear ambient gain (gainRA)
    pub(super) gain_rear_ambient: Smoother,
    /// Stereo width (0.0 = wide, 1.0 = narrow, 0.5 = balanced)
    pub(super) stereo_width: Smoother,
    pub(super) center_spread: Smoother,
    /// LFE gain (0.0 to 2.0)
    pub(super) lfe_gain: Smoother,
    pub(super) hr_sharpen: Smoother,
}

pub(super) struct UpmixerParams {
    /// LFE cutoff frequency in Hz
    pub(super) lfe_cutoff_hz: f32,
    /// Bandpass frequency in Hz (must be > `lfe_cutoff_hz`)
    pub(super) bandpass_hz: f32,
    /// High-resolution direct-path enhancement (multires)
    pub(super) enable_hr_direct: bool,
    // Low-latency mode
    pub(super) low_latency: bool,
    // Diagnostic bypass parameters
    pub(super) bypass_decorrelation: bool,
    pub(super) bypass_transient_detection: bool,
    pub(super) bypass_all_processing: bool,
    // Frequency resolution for ERB band analysis
    pub(super) frequency_resolution: String,
    /// Cached value of `analysis_smoothing_scale()` to avoid allocating a
    /// normalization `String` on every process block.
    pub(super) cached_analysis_smoothing_scale: f32,
}

pub(super) struct UpmixerParamSmoothers {
    /// Accepted source frames not yet committed to the frequency-table smoothers.
    pub(super) table_pending_frames: usize,
    /// Accepted source frames not yet committed to the per-FFT safety-cap control.
    pub(super) safety_pending_frames: usize,
    /// Smoother for `lfe_cutoff_hz` to prevent clicks when changing crossover frequency
    pub(super) lfe_cutoff_hz_smoother: Smoother,
    /// Smoother for `bandpass_hz` to prevent clicks when changing upmix crossover
    pub(super) bandpass_hz_smoother: Smoother,
    /// Smoother for `height_hf_cap_hz` to prevent clicks when changing height HF cap
    pub(super) height_hf_cap_hz_smoother: Smoother,
    /// Smoother for `safety_cap_db` to prevent clicks when changing safety cap
    pub(super) safety_cap_db_smoother: Smoother,
}

pub(super) struct UpmixerSafety {
    pub(super) final_target_delay: Vec<f64>,
    pub(super) final_target_cursor: usize,
    /// Safety cap on upmixer output peak (in dB)
    pub(super) safety_cap_db: f32,
    /// Previous safety scale for smoothing between blocks
    pub(super) prev_safety_scale: f32,
    /// Final post-OLA safety scale for the actual emitted samples
    pub(super) final_safety_scale: f64,
    /// Post-render control state follows emitted frames, independently of analysis.
    pub(super) final_cap_db: f64,
    pub(super) final_cap_cached_db: f64,
    pub(super) final_cap_linear: f32,
    pub(super) final_cap_retention: f64,
    pub(super) final_release_alpha: f64,
    // Auto-gain compensation: stereo input monitor vs stereo fold-down of
    // the rendered output, with gain applied to all output channels.
    pub(super) auto_gain_enabled: bool,
    pub(super) auto_gain_max_db: f32,
    pub(super) auto_gain_smoothing_ms: f32,
    pub(super) auto_gain: Option<MultichannelAutoGain>,
    // Original stereo source delayed by the renderer's fixed N-frame latency.
    // This ring advances even when AutoGain is disabled.
    pub(super) auto_gain_reference: Vec<f32>,
    pub(super) auto_gain_reference_position: usize,
    // Cached safety cap linear values (avoid per-block powf)
    // safety_cap_linear = 10^(safety_cap_db / 20)
    pub(super) safety_cap_linear: f32,
    // safety_cap_min_scale = 10^(-safety_cap_db / 20)
    pub(super) safety_cap_min_scale: f32,
}

pub(super) struct UpmixerSubharmonic {
    /// Sub-Harmonic Synthesis
    pub(super) enable_subharmonic_synth: bool,
    pub(super) subharmonic_gain: Smoother,
    // Sub-harmonic synth state
    pub(super) subharmonic_phase: f32,
    /// Envelope for smoothing sub-harmonic synthesis on/off transitions
    /// Ranges from 0.0 (off) to 1.0 (on), with smooth attack/release
    pub(super) subharmonic_envelope: f32,
    /// Smoothed amplitude envelope for sub-harmonic modulation (prevents raw AM distortion)
    pub(super) subharmonic_amp_envelope: f32,
    // 0=Velvet, 1=LFO
    // Sub-harmonic synthesis parameters
    pub(super) subharmonic_freq_hz: f32,
    pub(super) subharmonic_attack_ms: f32,
    pub(super) subharmonic_release_ms: f32,
    // Cached sub-harmonic envelope coefficients (recomputed in initialize() and when
    // subharmonic_freq_hz, subharmonic_attack_ms, subharmonic_release_ms change).
    /// Phase increment per sample: 2π * `subharmonic_freq_hz` / `sample_rate`
    pub(super) cached_subharmonic_phase_inc: f32,
    /// One-pole attack coefficient for envelope follower
    pub(super) cached_subharmonic_attack_coeff: f32,
    /// One-pole release coefficient for envelope follower
    pub(super) cached_subharmonic_release_coeff: f32,
}

pub(super) struct UpmixerDecorrelation {
    // Decorrelation Mode
    pub(super) decorrelation_mode: usize,
    // Decorrelation parameters
    pub(super) decorrelation_lfo_rate_hz: f32,
    pub(super) velvet_noise_duration_ms: f32,
    pub(super) velvet_noise_density: f32,
    // Decorrelation
    pub(super) decorrelation_filter_left: Vec<Complex<f32>>,
    pub(super) decorrelation_filter_right: Vec<Complex<f32>>,
    /// Per-output-channel decorrelation filters (one per surround/height channel)
    /// Front speakers and LFE get identity filters
    pub(super) decorrelation_filters: Vec<Vec<Complex<f32>>>,
    // LFO Decorrelation State
    pub(super) decor_base_phases_left: Vec<f32>,
    pub(super) decor_base_phases_right: Vec<f32>,
    pub(super) decor_lfo_phase: f32,
    /// Precomputed per-bin LFO depth table (depends on `sample_rate`, `fft_size`, `bandpass_hz`, `lfe_cutoff_hz`)
    pub(super) cached_lfo_depth_table: Vec<f32>,
    /// Current adaptive decorrelation strength (0.0 to 1.0)
    pub(super) decorrelation_strength: f32,
    /// Previous decorrelation strength for skipping redundant filter blends
    pub(super) prev_decorrelation_strength: f32,
    /// Pre-calculated blended decorrelation filters (one per channel)
    pub(super) blended_decorrelation_filters: Vec<Vec<Complex<f32>>>,
    /// Cross-fade counter for decorrelation mode/bypass transitions (blocks remaining)
    pub(super) decorrelation_crossfade_remaining: usize,
    /// Saved blended filters for cross-fading during decorrelation transitions
    pub(super) prev_blended_filters_for_crossfade: Vec<Vec<Complex<f32>>>,
}

pub(super) struct UpmixerSteering {
    // ERB Banding
    pub(super) erb_bands: Vec<usize>,
    // Start bin indices for each band
    // Logic Steering State
    pub(super) steering_alphas: Vec<f32>,
    // Per-band alpha
    pub(super) coherence_instant: Vec<f32>,
    pub(super) smoothed_coherence: Vec<f32>,
    pub(super) smoothed_diffuseness: Vec<f32>,
    pub(super) diffuseness_initialized: Vec<bool>,
    /// Ring buffer for median-filtered coherence (5-element per ERB band)
    pub(super) coherence_history: Vec<[f32; 5]>,
    /// Whether this band has observed a reliable non-silent coherence value.
    pub(super) coherence_initialized: Vec<bool>,
    /// Current write index in `coherence_history` ring buffer
    pub(super) coherence_history_idx: usize,
    // --- Intensity-vector DOA state (per ERB band) ---
    /// Smoothed DOA angle per ERB band (radians, from atan2 of active intensity)
    pub(super) doa_angle: Vec<f32>,
}

pub(super) struct UpmixerDialogue {
    // Dialogue detection parameters
    pub(super) dialogue_weight: Smoother,
    pub(super) voice_freq_min_hz: f32,
    pub(super) voice_freq_max_hz: f32,
    // Dialogue detection sub-weights
    pub(super) dialogue_centroid_weight: f32,
    pub(super) dialogue_variance_weight: f32,
    pub(super) dialogue_coherence_weight: f32,
    /// Normalized dialogue centroid weight (`w_c` in the weighted sum)
    pub(super) cached_dialogue_w_c: f32,
    /// Normalized dialogue variance weight (`w_v` in the weighted sum)
    pub(super) cached_dialogue_w_v: f32,
    /// Normalized dialogue coherence weight (`w_coh` in the weighted sum)
    pub(super) cached_dialogue_w_coh: f32,
    // Dialogue Detection State
    /// Smoothed spectral centroid (Hz) for dialogue detection
    pub(super) dialogue_spectral_centroid: f32,
    /// Smoothed temporal envelope variance for dialogue detection
    pub(super) dialogue_envelope_variance: f32,
    /// Previous frame RMS energy for envelope variance calculation
    pub(super) dialogue_prev_rms: f32,
    /// Dialogue probability (0.0 = no dialogue, 1.0 = strong dialogue)
    pub(super) dialogue_probability: f32,
    /// Slower dialogue control used by spatial decomposition and panning.
    /// Keeping this separate from raw detector probability prevents center/ambient
    /// and decorrelation controls from zippering when detection jitters.
    pub(super) dialogue_spatial_control: f32,
}

pub(super) struct UpmixerMl {
    // ML vocal detection parameters
    pub(super) enable_ml_detection: bool,
    pub(super) ml_model_path: String,
    #[cfg(feature = "onnx")]
    pub(super) mfcc_extractor: Option<super::ml_features::MfccExtractor>,
    #[cfg(feature = "onnx")]
    pub(super) ml_inference_handle: Option<super::ml_inference::MlInferenceHandle>,
}

pub(super) struct UpmixerSpectral {
    // PCA State (per band)
    pub(super) pca_cov_xx: Vec<f32>,
    pub(super) pca_cov_yy: Vec<f32>,
    pub(super) pca_cov_xy: Vec<Complex<f32>>,
    // Crossover complex gain tables (Linkwitz-Riley between mains and LFE)
    // Complex values preserve phase information for accurate crossover behavior
    pub(super) lfe_low_gains: Vec<Complex<f32>>,
    pub(super) mains_high_gains: Vec<Complex<f32>>,
    // Multi-source extraction (2nd eigenvector)
    /// Enable secondary source extraction using the 2nd PCA eigenvector.
    /// When a band contains two uncorrelated sources, the 2nd eigenvector captures
    /// the direction perpendicular to the dominant source and routes it to surrounds.
    pub(super) multi_source_extraction: bool,
    /// Threshold ratio lambda2/lambda1 above which the 2nd source is considered real.
    /// Range: 0.05-0.5, default 0.1.
    pub(super) multi_source_threshold: f32,
    /// Per-bin frequency-domain buffer for the secondary source (2nd eigenvector projection).
    /// Only populated when `multi_source_extraction` is enabled.
    pub(super) direct2: Vec<rustfft::num_complex::Complex<f32>>,
    /// Per-bin DOA angle (radians) for the secondary source.
    /// Copied from the ERB band's DOA angle during frequency domain processing.
    /// Used by panning.rs to steer direct2 to the correct surround speaker.
    pub(super) direct2_doa_per_bin: Vec<f32>,
}

pub(super) struct UpmixerHeight {
    /// Height channel gain (0.0 to 2.0)
    pub(super) height_gain: Smoother,
    pub(super) requested_height_gain: f32,
    pub(super) bypass_heights: bool,
    // Height channel parameters
    pub(super) height_hf_cap_hz: f32,
    pub(super) height_transient_reduction: Smoother,
    pub(super) height_direct_leak: Smoother,
    // Height channel mask per positive-frequency bin (HF emphasis + coherence gating)
    pub(super) height_band_gains: Vec<f32>,
    // Temporal smoothing buffer for height gains (previous frame)
    pub(super) height_band_gains_prev: Vec<f32>,
    // Temporary buffer for height gain smoothing (avoid real-time allocation)
    pub(super) height_band_gains_temp: Vec<f32>,
    // Precomputed per-bin frequency weights for height mask (hf_ratio^0.7)
    // Depends only on sample_rate, bandpass_hz, height_hf_cap_hz — recomputed in initialize()
    pub(super) height_freq_weights: Vec<f32>,
    pub(super) height_transient_env_slow: f32,
    // --- Height channel spectral flux gating ---
    /// Previous frame magnitude spectrum for height spectral flux (per bin)
    pub(super) height_prev_magnitude: Vec<f32>,
    /// Smoothed spectral flux for height onset detection
    pub(super) height_spectral_flux_smooth: f32,
    /// Per-bin height gate multiplier from spectral flux / coherence gating
    pub(super) height_flux_gate: Vec<f32>,
}

pub(super) struct UpmixerSurround {
    // Surround routing parameters
    pub(super) surround_direct_bleed: Smoother,
    pub(super) rear_ambient_boost: Smoother,
    pub(super) rear_late_reflection: Smoother,
    // Ambient/coherence parameters
    pub(super) ambient_boost: Smoother,
}

pub(super) struct UpmixerPanning {
    pub(super) pending_spectra: Vec<Vec<Complex<f32>>>,
    pub(super) direct_with_center_left: Vec<Complex<f32>>,
    pub(super) direct_with_center_right: Vec<Complex<f32>>,
    /// Panning gains for left source (pre-calculated for each speaker)
    pub(super) panning_gains_left: Vec<f32>,
    /// Panning gains for right source (pre-calculated for each speaker)
    pub(super) panning_gains_right: Vec<f32>,
    // Cached per-speaker flags (computed in recalculate_panning_gains, avoids string/float comparisons in hot path)
    /// True if speaker is front (|azimuth| < 80)
    pub(super) cached_is_front: Vec<bool>,
    /// True if speaker is height (elevation > 10)
    pub(super) cached_is_height: Vec<bool>,
    /// True if speaker is center (label == "C")
    pub(super) cached_is_center: Vec<bool>,
    /// Indices of channels that the HR path processes (front, non-LFE, non-height)
    pub(super) cached_hr_active_channels: Vec<usize>,
}

#[expect(
    clippy::struct_field_names,
    reason = "cached prefix groups the recomputed cache fields under the parent struct name"
)]
pub(super) struct UpmixerCache {
    // Cached bin indices for ERB-band and dialogue processing (recomputed in initialize()
    // and when lfe_cutoff_hz, bandpass_hz, voice_freq_min/max_hz, or sample_rate changes).
    /// Hz per FFT bin: `sample_rate` / `fft_size`
    pub(super) cached_freq_per_bin: f32,
    /// Bin index of the LFE crossover cutoff
    pub(super) cached_lfe_cutoff_bin: usize,
    /// Bin index of the bandpass upper bound
    pub(super) cached_bandpass_bin: usize,
    /// First bin of the voice frequency range for dialogue detection
    pub(super) cached_voice_start_bin: usize,
    /// Last bin of the voice frequency range for dialogue detection
    pub(super) cached_voice_end_bin: usize,
}

pub(super) struct UpmixerMainBuffers {
    // Processing buffers (allocated once, reused)
    /// Time domain buffer for left channel
    pub(super) time_domain_left: Vec<f32>,
    /// Time domain buffer for right channel
    pub(super) time_domain_right: Vec<f32>,
    /// Frequency domain buffer for left channel
    pub(super) freq_domain_left: Vec<Complex<f32>>,
    /// Frequency domain buffer for right channel
    pub(super) freq_domain_right: Vec<Complex<f32>>,
    // Intermediate buffers for upmixing algorithm
    pub(super) direct: Vec<Complex<f32>>,
    pub(super) direct_left: Vec<Complex<f32>>,
    pub(super) direct_right: Vec<Complex<f32>>,
    pub(super) ambient_left: Vec<Complex<f32>>,
    pub(super) ambient_right: Vec<Complex<f32>>,
    pub(super) lfe: Vec<Complex<f32>>,
    // Smoothing buffers for ICC calculation
    // Output time-domain buffers (one per output channel, variable length)
    pub(super) time_out_channels: Vec<Vec<f32>>,
    /// Input buffer accumulator for block-based processing
    pub(super) input_buffer: Vec<f32>,
    /// Number of samples currently in input buffer
    pub(super) input_buffer_fill: usize,
    /// Temporary input block for FFT processing (pre-allocated)
    pub(super) temp_input_block: Vec<f32>,
    /// Temporary frequency buffer for IFFT mixing (reused per channel)
    pub(super) temp_freq_out: Vec<Complex<f32>>,
    /// Periodic sqrt-Hann window for WOLA analysis/synthesis (pre-computed)
    pub(super) window: Vec<f32>,
    /// Pre-computed raised-cosine edge taper table for height channels (avoids `cos()` in hot path)
    pub(super) edge_taper_table: Vec<f32>,
}

pub(super) struct UpmixerOutput {
    /// Discard the negative-time half of the prefixed first analysis window.
    pub(super) startup_discard_remaining: usize,
    /// HR gain scheduled per ready main-output frame, independent of host reads.
    pub(super) hr_mix_gains: Vec<f32>,
    /// Optional deterministic gain targets consumed once per prepared main hop.
    #[cfg(test)]
    pub(super) hr_test_gain_sequence: Vec<f32>,
    #[cfg(test)]
    pub(super) hr_test_gain_sequence_position: usize,
    /// Selects the pre-AUD130 drain-time mixer as an independent test control.
    #[cfg(test)]
    pub(super) hr_use_pre_correction_mixer_for_test: bool,
    /// Output accumulator for overlap-add (flat interleaved ring buffer)
    /// Layout: [`ch0_f0`, `ch1_f0`, ..., `ch0_f1`, `ch1_f1`, ...]
    /// Buffer size in frames is always power-of-2 (4 * `fft_size`) for efficient masking
    pub(super) output_accumulator: Vec<f32>,
    /// Bitmask for ring buffer frame index (`buffer_frames` - 1), replaces % operator
    pub(super) output_accumulator_mask: usize,
    /// Number of valid frames in output accumulator
    pub(super) output_accumulator_fill: usize,
    /// Next frame position to add a block (tracks overlap-add offset)
    pub(super) next_add_position: usize,
    /// Current read frame position in the output accumulator ring buffer
    pub(super) output_read_position: usize,
    /// Absolute source frame represented by `output_read_position` after the
    /// negative-time startup prefix has been discarded.
    pub(super) source_read_position: u64,
    /// Total real or drain-zero input frames accepted since reset.
    pub(super) accepted_input_frames: u64,
    /// Source timestamp of the next main hop being prepared for HR mixing.
    pub(super) main_next_add_source_frame: i64,
    /// Earliest source frame allowed to use the resumed HR path.
    pub(super) hr_gain_resume_source_frame: u64,
    /// Pre-allocated output block buffer (reused to avoid allocations)
    pub(super) output_block: Vec<f32>,
}

#[expect(
    clippy::struct_field_names,
    reason = "hr prefix groups the high-resolution path fields under the parent struct name"
)]
pub(super) struct UpmixerHrBuffers {
    pub(super) hr_startup_discard_remaining: usize,
    /// Periodic sqrt-Hann window for high-resolution FFT path
    pub(super) hr_window: Vec<f32>,
    // High-resolution direct-path buffers (allocated once, reused)
    /// Input buffer accumulator for HR path (stereo interleaved)
    pub(super) hr_input_buffer: Vec<f32>,
    /// Number of samples currently in HR input buffer
    pub(super) hr_input_buffer_fill: usize,
    /// Temporary HR input block for FFT processing
    pub(super) hr_temp_input_block: Vec<f32>,
    /// Temporary HR frequency buffer for IFFT mixing
    pub(super) hr_temp_freq_out: Vec<Complex<f32>>,
    /// Pre-allocated temp buffer for delay-compensated HR input (avoids hot-path allocation)
    pub(super) hr_delay_temp: Vec<f32>,
    /// Delay buffer that phase-aligns the fast HR OLA path with the slow Main OLA path.
    /// Empty when both paths already have matching overlap latency.
    pub(super) hr_delay_buffer: Vec<f32>,
    /// Ring buffer cursor for delay buffer
    pub(super) hr_delay_cursor: usize,
    /// Time-domain buffer for left channel (HR path)
    pub(super) hr_time_domain_left: Vec<f32>,
    /// Time-domain buffer for right channel (HR path)
    pub(super) hr_time_domain_right: Vec<f32>,
    /// Frequency-domain buffer for left channel (HR path)
    pub(super) hr_freq_domain_left: Vec<Complex<f32>>,
    /// Frequency-domain buffer for right channel (HR path)
    pub(super) hr_freq_domain_right: Vec<Complex<f32>>,
    /// Per-channel HR output buffers in frequency/time domain
    pub(super) hr_time_out_channels: Vec<Vec<f32>>,
    /// Next position to add a HR block in the shared accumulator (reserved)
    pub(super) hr_next_add_position: usize,
    /// Source frame represented by the first sample of the next HR FFT block.
    /// Negative values describe the zero-prefixed startup region.
    pub(super) hr_next_add_source_frame: i64,
    // HR output accumulator
    pub(super) hr_output_accumulator: Vec<f32>,
    pub(super) hr_output_accumulator_mask: usize,
    pub(super) hr_output_accumulator_fill: usize,
    pub(super) hr_output_read_position: usize,
    /// Absolute input-frame tag for each HR output ring slot. `u64::MAX` marks
    /// a slot that is not part of the ready HR sequence.
    pub(super) hr_output_source_tags: Vec<u64>,
    /// Tracks whether HR input is being accumulated; a resume reseeds its
    /// prefix so partial samples from before the disabled interval are dropped.
    pub(super) hr_input_active: bool,
}

pub(super) struct UpmixerHrState {
    /// Smooth envelope for `enable_hr_direct` toggle (0.0=off, 1.0=on)
    pub(super) hr_direct_envelope: f32,
    pub(super) hr_transient_env: f32,
    pub(super) hr_energy_smooth: f32,
    /// Previous frame power spectrum (squared magnitude) for spectral flux calculation
    pub(super) prev_power_spectrum: Vec<f32>,
    /// Smoothed spectral flux for transient normalization
    pub(super) spectral_flux_smooth: f32,
    // Smoothing state
    pub(super) prev_hr_scale: f32,
}

/// Stereo to multi-channel surround upmixer using FFT-based Direct/Ambient decomposition
pub struct UpmixerPlugin {
    deferred_fft: DeferredFft,
    pub(super) surround_processor: Option<Box<SurroundProcessor>>,
    pub(super) multichannel_params: Box<UpmixerMultichannelParams>,
    #[cfg(feature = "qa")]
    pub(super) source_masks: crate::source_mask::SourceMasks,
    pub(super) drain: UpmixerDrain,
    pub(super) core: UpmixerCore,
    pub(super) fft: UpmixerFft,
    pub(super) gains: UpmixerGains,
    pub(super) params: UpmixerParams,
    pub(super) param_smoothers: UpmixerParamSmoothers,
    pub(super) safety: UpmixerSafety,
    pub(super) subharmonic: UpmixerSubharmonic,
    pub(super) decorrelation: UpmixerDecorrelation,
    pub(super) steering: UpmixerSteering,
    pub(super) dialogue: UpmixerDialogue,
    pub(super) ml: UpmixerMl,
    pub(super) spectral: UpmixerSpectral,
    pub(super) height: UpmixerHeight,
    pub(super) surround: UpmixerSurround,
    pub(super) panning: UpmixerPanning,
    pub(super) cache: UpmixerCache,
    pub(super) main_buffers: UpmixerMainBuffers,
    pub(super) output: UpmixerOutput,
    pub(super) hr_buffers: UpmixerHrBuffers,
    pub(super) hr_state: UpmixerHrState,
}

/// Allocation-free reasons why a surround control cannot be changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpmixerSurroundControlError {
    /// A drain has begun and the instance must be reset.
    Draining,
    /// The speaker selection has the wrong value type.
    InvalidSpeakerConfig,
    /// A different output layout needs a new instance.
    UnsupportedSpeakerConfig,
    /// The latency selection has the wrong value type.
    InvalidLowLatency,
    /// A different latency needs a new instance.
    UnsupportedLowLatency,
    /// Binaural preview is unavailable for surround input.
    UnsupportedBinaural,
    /// A stereo-only control is unavailable for surround input.
    UnsupportedStereoControl,
}

impl UpmixerSurroundControlError {
    /// Describe the rejection using the plugin's existing error wording.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::Draining => "Upmixer: reset before changing parameters after drain",
            Self::InvalidSpeakerConfig => "speaker_config must be an integer",
            Self::UnsupportedSpeakerConfig => {
                "changing the surround output layout requires a new plugin instance"
            }
            Self::InvalidLowLatency => "low_latency must be a boolean",
            Self::UnsupportedLowLatency => {
                "changing surround latency requires a new plugin instance"
            }
            Self::UnsupportedBinaural => "binaural preview is not supported for surround input",
            Self::UnsupportedStereoControl => {
                "this stereo-only control is not supported for surround input"
            }
        }
    }
}

impl UpmixerPlugin {
    /// Check a surround control without allocating an error message.
    /// `None` delegates to the ordinary setter; `Some(Ok(()))` is a no-op.
    ///
    /// # Errors
    /// Returns a typed reason if the stream is draining or the change is unsupported.
    #[must_use]
    pub fn preflight_surround_parameter(
        &self,
        id: &str,
        value: &ParameterValue,
    ) -> Option<Result<(), UpmixerSurroundControlError>> {
        use UpmixerSurroundControlError as Rejection;

        let processor = self.surround_processor.as_ref()?;
        if processor.is_draining() {
            return Some(Err(Rejection::Draining));
        }
        match id {
            "speaker_config" => Some(
                value
                    .as_int()
                    .ok_or(Rejection::InvalidSpeakerConfig)
                    .and_then(|index| {
                        if SPEAKER_CONFIGS.get(index as usize).copied()
                            == Some(self.core.speaker_config.id)
                        {
                            Ok(())
                        } else {
                            Err(Rejection::UnsupportedSpeakerConfig)
                        }
                    }),
            ),
            "low_latency" => Some(
                value
                    .as_bool()
                    .ok_or(Rejection::InvalidLowLatency)
                    .and_then(|enabled| {
                        if enabled == self.params.low_latency {
                            Ok(())
                        } else {
                            Err(Rejection::UnsupportedLowLatency)
                        }
                    }),
            ),
            "binaural_preview" => Some(if value.as_bool() == Some(false) {
                Ok(())
            } else {
                Err(Rejection::UnsupportedBinaural)
            }),
            "auto_gain_enabled" | "enable_subharmonic_synth" => {
                Some(if value.as_bool() == Some(false) {
                    Ok(())
                } else {
                    Err(Rejection::UnsupportedStereoControl)
                })
            }
            _ => None,
        }
    }

    /// Return a snapshot of internal control signals for offline diagnostics.
    #[must_use]
    pub fn diagnostics(&self) -> UpmixerDiagnostics {
        UpmixerDiagnostics {
            sample_rate: self.core.sample_rate,
            fft_size: self.core.fft_size,
            hop_size: self.core.hop_size,
            output_channels: self.core.num_output_channels,
            speaker_config: self.core.speaker_config.id.to_string(),
            dialogue_probability: self.dialogue.dialogue_probability,
            dialogue_spatial_control: self.dialogue.dialogue_spatial_control,
            dialogue_spectral_centroid_hz: self.dialogue.dialogue_spectral_centroid,
            dialogue_envelope_variance: self.dialogue.dialogue_envelope_variance,
            decorrelation_strength: self.decorrelation.decorrelation_strength,
            hr_direct_envelope: self.hr_state.hr_direct_envelope,
            hr_transient_env: self.hr_state.hr_transient_env,
            height_transient_env: self.height.height_transient_env_slow,
            spectral_flux_smooth: self.hr_state.spectral_flux_smooth,
            height_spectral_flux_smooth: self.height.height_spectral_flux_smooth,
            safety_scale: self
                .safety
                .prev_safety_scale
                .min(self.safety.final_safety_scale as f32),
            output_accumulator_fill: self.output.output_accumulator_fill,
            height_gain: control_stats(&self.height.height_band_gains),
            height_flux_gate: control_stats(&self.height.height_flux_gate),
            coherence: control_stats(&self.steering.smoothed_coherence),
        }
    }

    /// Create a new upmixer plugin with speaker configuration
    ///
    /// # Arguments
    /// * `fft_size` - FFT size (power of two, at least 2; recommended: 2048)
    /// * `speaker_config_id` - Speaker configuration ("5.1", "7.1", "5.1.4", etc.)
    /// * `gain_front_direct` - Gain for direct sound in front channels (default: 1.0)
    /// * `gain_front_ambient` - Gain for ambient sound in front channels (default: 0.5)
    /// * `gain_rear_ambient` - Gain for ambient sound in rear channels (default: 1.0)
    /// * `height_gain` - Gain for height channels (default: 1.0)
    /// * `lfe_gain` - Gain for LFE/subwoofer channel (default: 1.0)
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        fft_size: usize,
        speaker_config_id: &str,
        gain_front_direct: f32,
        gain_front_ambient: f32,
        gain_rear_ambient: f32,
        lfe_cutoff_hz: f32,
        stereo_width: f32,
        bandpass_hz: f32,
        height_gain: f32,
        lfe_gain: f32,
        enable_subharmonic_synth: bool,
        subharmonic_gain: f32,
    ) -> Self {
        assert!(
            fft_size >= MIN_FFT_SIZE && fft_size.is_power_of_two(),
            "FFT size must be a power of 2 and at least 2"
        );
        assert!(
            (20.0..=180.0).contains(&lfe_cutoff_hz),
            "LFE cutoff must be between 20-180 Hz"
        );
        assert!(
            (0.0..=1.0).contains(&stereo_width),
            "Stereo width must be between 0.0-1.0"
        );
        assert!(
            bandpass_hz > lfe_cutoff_hz,
            "Bandpass frequency must be greater than LFE cutoff"
        );

        let sample_rate = 44_100.0; // Will be updated in initialize()
        let mut planner = RealFftPlanner::<f32>::new();
        let fft_forward = planner.plan_fft_forward(fft_size);
        let fft_inverse = planner.plan_fft_inverse(fft_size);

        let zero_complex = Complex::new(0.0, 0.0);
        let spectrum_size = fft_size / 2 + 1;

        // Periodic sqrt-Hann WOLA window. Analysis * synthesis = periodic Hann,
        // which is COLA at 50% overlap while forcing modified IFFT block edges
        // to zero before overlap-add.
        let window = periodic_sqrt_hann_window(fft_size);

        // 50% overlap requires fft_size/2 hop size
        let hop_size = fft_size / 2;

        // High-resolution path uses a shorter FFT for improved direct-path
        // time resolution. For now this is internal and disabled by default.
        let hr_fft_size = 512;
        let hr_spectrum_size = hr_fft_size / 2 + 1;
        let hr_fft_forward = planner.plan_fft_forward(hr_fft_size);
        let hr_fft_inverse = planner.plan_fft_inverse(hr_fft_size);

        let hr_window = periodic_sqrt_hann_window(hr_fft_size);

        // Pre-compute raised-cosine edge taper for height channels (64 values)
        const TAPER_LEN: usize = 64;
        let edge_taper_table: Vec<f32> = (0..TAPER_LEN)
            .map(|i| {
                let t = i as f32 / TAPER_LEN as f32;
                0.5 * (1.0 - (std::f32::consts::PI * t).cos())
            })
            .collect();

        // Get speaker configuration
        let speaker_config = get_speaker_config(speaker_config_id).unwrap_or_else(|| {
            log::info!(
                "Invalid speaker config '{speaker_config_id}', falling back to 5.1"
            );
            get_speaker_config("5.1").unwrap()
        });

        let num_output_channels = speaker_config.total_channels;

        // Panning gains will be calculated by recalculate_panning_gains() below.
        let panning_gains_left = Vec::with_capacity(num_output_channels);
        let panning_gains_right = Vec::with_capacity(num_output_channels);

        // Main output may wait for the fixed 512-frame HR lookahead when the
        // selected main FFT is smaller than the high-resolution transform.
        let accumulator_frames = fft_size.max(hr_fft_size) * 4;
        // HR output advances by hr_fft_size / 2 frames per block. Its ring must
        // hold at least that hop even when the main FFT is shorter than the HR FFT.
        let hr_accumulator_frames = fft_size.max(hr_fft_size) * 4;
        debug_assert!(accumulator_frames.is_power_of_two());
        let output_accumulator = vec![0.0; accumulator_frames * num_output_channels];
        let output_accumulator_mask = accumulator_frames - 1;

        // Allocate output buffers for each channel
        let time_out_channels = vec![vec![0.0; fft_size]; num_output_channels];

        let core = UpmixerCore {
            fft_size,

            hop_size,

            sample_rate,

            speaker_config,

            num_output_channels,

            binaural_preview: false,

            defer_surround_analysis: false,

            latency_filled: 0,

            startup_padding_remaining: fft_size.max(hr_fft_size),

            cached_parameters: Vec::new(),
        };

        let mut fft = UpmixerFft {
            scratch: Vec::new(),
            fft_forward,

            fft_inverse,

            hr_fft_size,

            hr_fft_forward,

            hr_fft_inverse,
        };
        fft.prepare_scratch();

        let gains = UpmixerGains {
            clock_phase: 0,
            pending_frames: 0,
            gain_front_direct: Smoother::new(gain_front_direct, 5.0, sample_rate),

            gain_front_ambient: Smoother::new(gain_front_ambient, 5.0, sample_rate),

            gain_rear_ambient: Smoother::new(gain_rear_ambient, 5.0, sample_rate),

            stereo_width: Smoother::new(stereo_width, 5.0, sample_rate),

            center_spread: Smoother::new(default_center_spread(), 5.0, sample_rate),

            lfe_gain: Smoother::new(lfe_gain, 5.0, sample_rate),

            hr_sharpen: Smoother::new(1.0, 5.0, sample_rate),
        };

        let params = UpmixerParams {
            lfe_cutoff_hz,

            bandpass_hz,

            enable_hr_direct: true,

            low_latency: false,

            bypass_decorrelation: default_bypass_decorrelation(),

            bypass_transient_detection: default_bypass_transient_detection(),

            bypass_all_processing: default_bypass_all_processing(),

            frequency_resolution: default_frequency_resolution(),

            cached_analysis_smoothing_scale: Self::compute_analysis_smoothing_scale(
                &default_frequency_resolution(),
                fft_size,
            ),
        };

        let param_smoothers = UpmixerParamSmoothers {
            table_pending_frames: 0,
            safety_pending_frames: 0,
            lfe_cutoff_hz_smoother: Smoother::new(lfe_cutoff_hz, 5.0, sample_rate),

            bandpass_hz_smoother: Smoother::new(bandpass_hz, 5.0, sample_rate),

            height_hf_cap_hz_smoother: Smoother::new(default_height_hf_cap_hz(), 5.0, sample_rate),

            safety_cap_db_smoother: Smoother::new(default_safety_cap_db(), 5.0, sample_rate),
        };

        let safety = UpmixerSafety {
            final_target_delay: Vec::new(),
            final_target_cursor: 0,
            safety_cap_db: default_safety_cap_db(),

            prev_safety_scale: 1.0,

            final_safety_scale: 1.0,
            final_cap_db: f64::from(default_safety_cap_db()),
            final_cap_cached_db: f64::from(default_safety_cap_db()),
            final_cap_linear: fast_pow10(default_safety_cap_db() / 20.0),
            final_cap_retention: super::output::safety_clock_coefficients(sample_rate).0,
            final_release_alpha: super::output::safety_clock_coefficients(sample_rate).1,

            auto_gain_enabled: false,

            auto_gain_max_db: 12.0,

            auto_gain_smoothing_ms: 100.0,

            auto_gain: Some(
                MultichannelAutoGain::new(
                    sample_rate,
                    AutoGainParams {
                        enabled: false,
                        loudness_type: AutoGainLoudnessType::Momentary,
                        max_gain_db: 12.0,
                        smoothing_ms: 100.0,
                    },
                )
                .expect("the constructor's fixed stereo 44100 Hz meter is supported"),
            ),
            auto_gain_reference: vec![0.0; fft_size.max(hr_fft_size) * 2],
            auto_gain_reference_position: 0,

            safety_cap_linear: if default_safety_cap_db() >= 0.0 {
                fast_pow10(default_safety_cap_db() / 20.0)
            } else {
                1.0
            },

            safety_cap_min_scale: if default_safety_cap_db() >= 0.0 {
                fast_pow10(-default_safety_cap_db() / 20.0)
            } else {
                0.0
            },
        };

        let subharmonic = UpmixerSubharmonic {
            enable_subharmonic_synth,

            subharmonic_gain: Smoother::new(subharmonic_gain, 5.0, sample_rate),

            subharmonic_freq_hz: default_subharmonic_freq_hz(),

            subharmonic_attack_ms: default_subharmonic_attack_ms(),

            subharmonic_release_ms: default_subharmonic_release_ms(),

            subharmonic_phase: 0.0,

            subharmonic_envelope: 0.0,

            subharmonic_amp_envelope: 0.0,

            cached_subharmonic_phase_inc: 0.0,

            cached_subharmonic_attack_coeff: 0.0,

            cached_subharmonic_release_coeff: 0.0,
        };

        let decorrelation = UpmixerDecorrelation {
            decorrelation_mode: 0,

            decorrelation_lfo_rate_hz: default_decorrelation_lfo_rate_hz(),

            velvet_noise_duration_ms: default_velvet_noise_duration_ms(),

            velvet_noise_density: default_velvet_noise_density(),

            decorrelation_filter_left: vec![zero_complex; spectrum_size],

            decorrelation_filter_right: vec![zero_complex; spectrum_size],

            decorrelation_filters: Vec::new(),

            decor_base_phases_left: Vec::new(),

            decor_base_phases_right: Vec::new(),

            decor_lfo_phase: 0.0,

            cached_lfo_depth_table: Vec::new(),

            decorrelation_strength: 1.0,

            prev_decorrelation_strength: -1.0,

            blended_decorrelation_filters: vec![
                vec![Complex::new(1.0, 0.0); fft_size / 2 + 1];
                num_output_channels
            ],

            decorrelation_crossfade_remaining: 0,

            prev_blended_filters_for_crossfade: Vec::new(),
        };

        let steering = UpmixerSteering {
            erb_bands: Vec::new(),

            steering_alphas: Vec::new(),

            coherence_instant: Vec::new(),

            smoothed_coherence: Vec::new(),

            smoothed_diffuseness: Vec::new(),

            diffuseness_initialized: Vec::new(),

            coherence_history: Vec::new(),

            coherence_initialized: Vec::new(),

            coherence_history_idx: 0,

            doa_angle: Vec::new(),
        };

        let dialogue = UpmixerDialogue {
            dialogue_weight: Smoother::new(default_dialogue_weight(), 5.0, sample_rate),

            voice_freq_min_hz: default_voice_freq_min_hz(),

            voice_freq_max_hz: default_voice_freq_max_hz(),

            dialogue_centroid_weight: default_dialogue_centroid_weight(),

            dialogue_variance_weight: default_dialogue_variance_weight(),

            dialogue_coherence_weight: default_dialogue_coherence_weight(),

            cached_dialogue_w_c: 0.333,

            cached_dialogue_w_v: 0.333,

            cached_dialogue_w_coh: 0.334,

            dialogue_spectral_centroid: 0.0,

            dialogue_envelope_variance: 0.0,

            dialogue_prev_rms: 0.0,

            dialogue_probability: 0.0,

            dialogue_spatial_control: 0.0,
        };

        let ml = UpmixerMl {
            enable_ml_detection: false,

            ml_model_path: String::new(),

            #[cfg(feature = "onnx")]
            mfcc_extractor: None,

            #[cfg(feature = "onnx")]
            ml_inference_handle: None,
        };

        let spectral = UpmixerSpectral {
            pca_cov_xx: Vec::new(),

            pca_cov_yy: Vec::new(),

            pca_cov_xy: Vec::new(),

            lfe_low_gains: vec![Complex::new(1.0, 0.0); spectrum_size],

            mains_high_gains: vec![Complex::new(1.0, 0.0); spectrum_size],

            multi_source_extraction: false,

            multi_source_threshold: 0.1,

            direct2: vec![zero_complex; spectrum_size],

            direct2_doa_per_bin: vec![0.0; spectrum_size],
        };

        let height = UpmixerHeight {
            height_gain: Smoother::new(height_gain, 5.0, sample_rate),
            requested_height_gain: height_gain,
            bypass_heights: false,

            height_hf_cap_hz: default_height_hf_cap_hz(),

            height_transient_reduction: Smoother::new(
                default_height_transient_reduction(),
                5.0,
                sample_rate,
            ),

            height_direct_leak: Smoother::new(default_height_direct_leak(), 5.0, sample_rate),

            height_band_gains: vec![frequency_domain::HEIGHT_MASK_FLOOR; spectrum_size],

            height_band_gains_prev: vec![frequency_domain::HEIGHT_MASK_FLOOR; spectrum_size],

            height_band_gains_temp: vec![0.0; spectrum_size],

            height_freq_weights: vec![0.0; spectrum_size],

            height_transient_env_slow: 0.0,

            height_prev_magnitude: vec![0.0; spectrum_size],

            height_spectral_flux_smooth: 0.0,

            height_flux_gate: vec![0.0; spectrum_size],
        };

        let surround = UpmixerSurround {
            surround_direct_bleed: Smoother::new(default_surround_direct_bleed(), 5.0, sample_rate),

            rear_ambient_boost: Smoother::new(default_rear_ambient_boost(), 5.0, sample_rate),

            rear_late_reflection: Smoother::new(default_rear_late_reflection(), 5.0, sample_rate),

            ambient_boost: Smoother::new(default_ambient_boost(), 5.0, sample_rate),
        };

        let panning = UpmixerPanning {
            pending_spectra: vec![vec![zero_complex; spectrum_size]; num_output_channels],
            direct_with_center_left: vec![zero_complex; spectrum_size],
            direct_with_center_right: vec![zero_complex; spectrum_size],
            panning_gains_left,

            panning_gains_right,

            cached_is_front: Vec::new(),

            cached_is_height: Vec::new(),

            cached_is_center: Vec::new(),

            cached_hr_active_channels: Vec::new(),
        };

        let cache = UpmixerCache {
            cached_freq_per_bin: 0.0,

            cached_lfe_cutoff_bin: 0,

            cached_bandpass_bin: 0,

            cached_voice_start_bin: 0,

            cached_voice_end_bin: 0,
        };

        let main_buffers = UpmixerMainBuffers {
            time_domain_left: vec![0.0; fft_size],

            time_domain_right: vec![0.0; fft_size],

            freq_domain_left: vec![zero_complex; spectrum_size],

            freq_domain_right: vec![zero_complex; spectrum_size],

            direct: vec![zero_complex; spectrum_size],

            direct_left: vec![zero_complex; spectrum_size],

            direct_right: vec![zero_complex; spectrum_size],

            ambient_left: vec![zero_complex; spectrum_size],

            ambient_right: vec![zero_complex; spectrum_size],

            lfe: vec![zero_complex; spectrum_size],

            time_out_channels,

            input_buffer: vec![0.0; fft_size * 2],

            input_buffer_fill: hop_size * 2,

            temp_input_block: vec![0.0; fft_size * 2],

            temp_freq_out: vec![zero_complex; spectrum_size],

            window,

            edge_taper_table,
        };

        let output = UpmixerOutput {
            startup_discard_remaining: hop_size,
            hr_mix_gains: vec![0.0; accumulator_frames],
            #[cfg(test)]
            hr_test_gain_sequence: Vec::new(),
            #[cfg(test)]
            hr_test_gain_sequence_position: 0,
            #[cfg(test)]
            hr_use_pre_correction_mixer_for_test: false,
            output_accumulator,

            output_accumulator_mask,

            output_accumulator_fill: 0,

            next_add_position: 0,

            output_read_position: 0,

            source_read_position: 0,

            accepted_input_frames: 0,

            main_next_add_source_frame: -(hop_size as i64),

            hr_gain_resume_source_frame: 0,

            output_block: vec![0.0; fft_size * num_output_channels],
        };

        let hr_delay_buffer = vec![0.0; hr_delay_buffer_len(fft_size, hop_size, hr_fft_size)];
        let hr_source_startup_discard_frames = hr_fft_size / 2 + hr_delay_buffer.len() / 2;
        let hr_buffers = UpmixerHrBuffers {
            hr_startup_discard_remaining: hr_source_startup_discard_frames,
            hr_window,

            hr_input_buffer: vec![0.0; hr_fft_size * 2],

            hr_input_buffer_fill: hr_fft_size,

            hr_temp_input_block: vec![0.0; hr_fft_size * 2],

            hr_temp_freq_out: vec![zero_complex; hr_spectrum_size],

            hr_time_domain_left: vec![0.0; hr_fft_size],

            hr_time_domain_right: vec![0.0; hr_fft_size],

            hr_freq_domain_left: vec![zero_complex; hr_spectrum_size],

            hr_freq_domain_right: vec![zero_complex; hr_spectrum_size],

            hr_time_out_channels: vec![vec![0.0; hr_fft_size]; num_output_channels],

            hr_delay_temp: vec![0.0; fft_size * 2],

            hr_delay_buffer,

            hr_delay_cursor: 0,

            hr_output_accumulator: vec![0.0; hr_accumulator_frames * num_output_channels],

            hr_output_accumulator_mask: hr_accumulator_frames - 1,

            hr_output_accumulator_fill: 0,

            hr_next_add_position: 0,

            hr_output_read_position: 0,

            hr_next_add_source_frame: -(hr_source_startup_discard_frames as i64),

            hr_output_source_tags: vec![u64::MAX; hr_accumulator_frames],

            hr_input_active: false,
        };

        let hr_state = UpmixerHrState {
            hr_direct_envelope: 1.0,

            hr_transient_env: 0.0,

            hr_energy_smooth: 0.0,

            prev_power_spectrum: vec![0.0; spectrum_size],

            spectral_flux_smooth: 0.0,

            prev_hr_scale: 0.0,
        };

        let mut plugin = Self {
            deferred_fft: DeferredFft::default(),
            surround_processor: None,
            multichannel_params: Box::default(),
            #[cfg(feature = "qa")]
            source_masks: crate::source_mask::SourceMasks::default(),
            drain: UpmixerDrain::new(hop_size, num_output_channels),
            core,

            fft,

            gains,

            params,

            param_smoothers,

            safety,

            subharmonic,

            decorrelation,

            steering,

            dialogue,

            ml,

            spectral,

            height,

            surround,

            panning,

            cache,

            main_buffers,

            output,

            hr_buffers,

            hr_state,
        };

        // Calculate panning gains for stereo sources (left at +30°, right at -30°)
        plugin.recalculate_panning_gains();
        plugin.rebuild_cached_parameters();

        plugin
    }

    /// Helper: convert `speaker_config.id` to `SPEAKER_CONFIGS` index
    pub(super) fn speaker_config_index(&self) -> usize {
        SPEAKER_CONFIGS
            .iter()
            .position(|&s| s == self.core.speaker_config.id)
            .unwrap_or(2) // default to "5.1" at index 2
    }

    pub(super) fn effective_output_channels(&self) -> usize {
        if self.core.binaural_preview {
            2
        } else {
            self.core.num_output_channels
        }
    }

    pub(super) fn ensure_auto_gain(&mut self) -> PluginResult<()> {
        if self.safety.auto_gain.is_none() {
            self.safety.auto_gain = Some(MultichannelAutoGain::new(
                self.core.sample_rate,
                AutoGainParams {
                    enabled: self.safety.auto_gain_enabled,
                    loudness_type: AutoGainLoudnessType::Momentary,
                    max_gain_db: self.safety.auto_gain_max_db,
                    smoothing_ms: self.safety.auto_gain_smoothing_ms,
                },
            )?);
        }
        Ok(())
    }

    pub(super) fn apply_auto_gain(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        num_frames: usize,
        out_ch: usize,
    ) -> PluginResult<()> {
        if num_frames == 0 {
            return Ok(());
        }
        let speaker_config = self.core.speaker_config;
        let reference_frames = self.output_latency_frames();
        let auto_gain = self
            .safety
            .auto_gain
            .as_mut()
            .expect("AutoGain is prepared during construction and initialization");
        if self.params.bypass_all_processing {
            return auto_gain.measure_aligned_and_apply(
                input,
                output,
                num_frames,
                out_ch,
                speaker_config,
            );
        }

        // Read each old reference span before overwriting it. A callback may
        // wrap this ring many times; writing the full input first loses history.
        let mut position = 0;
        while position < num_frames {
            let cursor = self.safety.auto_gain_reference_position;
            let frames = (num_frames - position).min(reference_frames - cursor);
            let end = position + frames;
            let reference = &mut self.safety.auto_gain_reference[cursor * 2..(cursor + frames) * 2];
            auto_gain.measure_aligned_and_apply(
                reference,
                &mut output[position * out_ch..end * out_ch],
                frames,
                out_ch,
                speaker_config,
            )?;
            reference.copy_from_slice(&input[position * 2..end * 2]);
            self.safety.auto_gain_reference_position = (cursor + frames) % reference_frames;
            position = end;
        }
        Ok(())
    }

    /// Both paths share the high-resolution lookahead when its fixed 512-frame
    /// window is longer than the selected main FFT.
    pub(super) fn output_latency_frames(&self) -> usize {
        self.core.fft_size.max(self.fft.hr_fft_size) + self.deferred_extra_frames()
    }

    fn deferred_fft_enabled(&self) -> bool {
        self.core.defer_surround_analysis
            && self.core.sample_rate >= 96_000.0
            && self.core.hop_size >= MIN_DEFERRED_HOP_FRAMES
            && self.core.num_output_channels <= 16
    }

    fn deferred_extra_frames(&self) -> usize {
        if self.deferred_fft_enabled() {
            self.core
                .num_output_channels
                .div_ceil(DEFERRED_CHANNELS_PER_STEP)
                * DEFERRED_STEP_FRAMES
        } else {
            0
        }
    }

    /// Start a fresh HR source timeline at the current accepted input frame.
    /// Zero padding preserves the hop grid while excluding history before the
    /// restart position from the resumed HR output.
    fn reset_hr_source_timeline(&mut self, source_frame: u64) {
        let startup_discard = self.hr_source_startup_discard_frames();
        let ring_mask = self.hr_buffers.hr_output_accumulator_mask;
        let source_index = usize::try_from(source_frame).expect("audio source frame fits usize");
        // Keep the restarted HR windows on their original hop grid. Prefix the
        // missing pre-restart samples with zeros so a partial main hop cannot
        // request an HR frame before its analysis window has been accepted.
        let prefix_frames = source_index % (self.fft.hr_fft_size / 2);
        let aligned_source_frame = source_frame - prefix_frames as u64;
        let ring_position = (source_index - prefix_frames) & ring_mask;

        self.hr_buffers.hr_input_buffer.fill(0.0);
        self.hr_buffers.hr_input_buffer_fill = self.fft.hr_fft_size + prefix_frames * 2;
        self.hr_buffers.hr_delay_buffer.fill(0.0);
        self.hr_buffers.hr_delay_cursor = 0;
        // The first fresh window contains one full hop before the restart
        // point, even when the absolute source position is already positive.
        // Discard it so pre-toggle samples cannot re-enter the resumed stream.
        self.hr_buffers.hr_startup_discard_remaining = startup_discard;
        self.hr_buffers.hr_next_add_position = ring_position;
        self.hr_buffers.hr_next_add_source_frame = i64::try_from(aligned_source_frame)
            .expect("audio source frame fits i64")
            - startup_discard as i64;
        self.hr_buffers.hr_output_read_position = ring_position;
        self.hr_buffers.hr_output_accumulator.fill(0.0);
        self.hr_buffers.hr_output_source_tags.fill(u64::MAX);
        self.hr_buffers.hr_output_accumulator_fill = 0;
        // Main frames may already be buffered for output. Their old HR samples
        // were cleared above, so clear the matching pending gains as well.
        self.output.hr_mix_gains.fill(0.0);
        self.output.hr_gain_resume_source_frame = source_frame;
        self.hr_buffers.hr_input_active = true;
    }

    pub(super) fn canonical_frequency_resolution(value: &str) -> &'static str {
        let mut normalized = String::with_capacity(value.len());
        for ch in value.chars() {
            match ch {
                ' ' | '-' => normalized.push('_'),
                _ => normalized.push(ch.to_ascii_lowercase()),
            }
        }

        match normalized.as_str() {
            "fine_erb" => "fine_erb",
            "per_bin" => "per_bin",
            _ => "erb",
        }
    }

    pub(super) fn frequency_resolution_from_index(index: usize) -> &'static str {
        match index {
            1 => "fine_erb",
            2 => "per_bin",
            _ => "erb",
        }
    }

    pub(super) fn frequency_resolution_index(&self) -> usize {
        match Self::canonical_frequency_resolution(&self.params.frequency_resolution) {
            "fine_erb" => 1,
            "per_bin" => 2,
            _ => 0,
        }
    }

    /// Compute the analysis smoothing scale from a canonical frequency-resolution
    /// string. Kept as a standalone helper so it can be used during construction
    /// before `self` is fully built.
    pub(super) fn compute_analysis_smoothing_scale(
        canonical_frequency_resolution: &str,
        fft_size: usize,
    ) -> f32 {
        let resolution_scale = match canonical_frequency_resolution {
            "fine_erb" => 0.65,
            "per_bin" => 0.45,
            _ => 1.0,
        };
        let latency_scale = if fft_size > 1024 { 0.70 } else { 1.0 };
        resolution_scale * latency_scale
    }

    pub(super) fn reset_analysis_state_for_current_resolution(&mut self) {
        let canonical = Self::canonical_frequency_resolution(&self.params.frequency_resolution);
        self.params.frequency_resolution = canonical.to_string();
        self.params.cached_analysis_smoothing_scale = Self::compute_analysis_smoothing_scale(
            &self.params.frequency_resolution,
            self.core.fft_size,
        );

        if self.core.sample_rate <= 0.0 || self.core.fft_size == 0 {
            return;
        }

        self.calculate_erb_bands();
        let num_bands = self.steering.erb_bands.len();
        self.steering.steering_alphas = vec![0.15; num_bands];
        self.spectral.pca_cov_xx = vec![0.0; num_bands];
        self.spectral.pca_cov_yy = vec![0.0; num_bands];
        self.spectral.pca_cov_xy = vec![Complex::new(0.0, 0.0); num_bands];
        self.steering.coherence_instant = vec![0.0; num_bands];
        self.steering.smoothed_coherence = vec![0.0; num_bands];
        self.steering.smoothed_diffuseness = vec![0.0; num_bands];
        self.steering.diffuseness_initialized = vec![false; num_bands];
        self.steering.coherence_history = vec![[0.0; 5]; num_bands];
        self.steering.coherence_initialized = vec![false; num_bands];
        self.steering.doa_angle = vec![0.0; num_bands];
        self.steering.coherence_history_idx = 0;
        self.decorrelation.prev_decorrelation_strength = -1.0;
    }

    pub(super) fn binaural_preview_gains_for_channel(&self, ch: usize) -> (f32, f32) {
        let Some(speaker) = self.core.speaker_config.speakers.get(ch) else {
            return (0.0, 0.0);
        };

        if speaker.is_lfe {
            return (0.35, 0.35);
        }

        let pan = ((speaker.azimuth.clamp(-90.0, 90.0) + 90.0) / 180.0).clamp(0.0, 1.0);
        let angle = pan * std::f32::consts::FRAC_PI_2;
        let height_scale = if speaker.elevation.abs() > 10.0 {
            0.75
        } else {
            1.0
        };
        let preview_headroom = 0.65;

        (
            angle.sin() * height_scale * preview_headroom,
            angle.cos() * height_scale * preview_headroom,
        )
    }

    pub(super) fn fold_accumulator_frame_to_binaural(
        &self,
        accumulator: &[f32],
        base: usize,
    ) -> (f32, f32) {
        let mut left = 0.0;
        let mut right = 0.0;
        for ch in 0..self.core.num_output_channels {
            let sample = accumulator[base + ch];
            let (left_gain, right_gain) = self.binaural_preview_gains_for_channel(ch);
            left += sample * left_gain;
            right += sample * right_gain;
        }
        (left, right)
    }

    /// Get the f64 value of parameter at PARAMS index.
    /// Order must match `params::PARAMS` exactly.
    pub(super) fn param_value(&self, index: usize) -> Option<f64> {
        match index {
            0 => Some(self.speaker_config_index() as f64),
            1 => Some(f64::from(self.gains.gain_front_direct.target())),
            2 => Some(f64::from(self.gains.gain_front_ambient.target())),
            3 => Some(f64::from(self.gains.gain_rear_ambient.target())),
            4 => Some(f64::from(self.height.requested_height_gain)),
            5 => Some(f64::from(self.gains.lfe_gain.target())),
            6 => Some(f64::from(self.param_smoothers.lfe_cutoff_hz_smoother.target())),
            7 => Some(if self.subharmonic.enable_subharmonic_synth {
                1.0
            } else {
                0.0
            }),
            8 => Some(f64::from(self.subharmonic.subharmonic_gain.target())),
            9 => Some(f64::from(self.subharmonic.subharmonic_freq_hz)),
            10 => Some(f64::from(self.subharmonic.subharmonic_attack_ms)),
            11 => Some(f64::from(self.subharmonic.subharmonic_release_ms)),
            12 => Some(f64::from(self.gains.stereo_width.target())),
            13 => Some(f64::from(self.gains.center_spread.target())),
            14 => Some(f64::from(self.param_smoothers.bandpass_hz_smoother.target())),
            15 => Some(if self.params.enable_hr_direct {
                1.0
            } else {
                0.0
            }),
            16 => Some(f64::from(self.gains.hr_sharpen.target())),
            17 => Some(f64::from(self.surround.ambient_boost.target())),
            18 => Some(self.decorrelation.decorrelation_mode as f64),
            19 => Some(f64::from(self.decorrelation.decorrelation_lfo_rate_hz)),
            20 => Some(f64::from(self.decorrelation.velvet_noise_duration_ms)),
            21 => Some(f64::from(self.decorrelation.velvet_noise_density)),
            22 => Some(f64::from(self.param_smoothers.height_hf_cap_hz_smoother.target())),
            23 => Some(f64::from(self.height.height_transient_reduction.target())),
            24 => Some(f64::from(self.height.height_direct_leak.target())),
            25 => Some(f64::from(self.surround.surround_direct_bleed.target())),
            26 => Some(f64::from(self.surround.rear_ambient_boost.target())),
            27 => Some(f64::from(self.surround.rear_late_reflection.target())),
            28 => Some(f64::from(self.dialogue.dialogue_weight.target())),
            29 => Some(f64::from(self.dialogue.voice_freq_min_hz)),
            30 => Some(f64::from(self.dialogue.voice_freq_max_hz)),
            31 => Some(f64::from(self.dialogue.dialogue_centroid_weight)),
            32 => Some(f64::from(self.dialogue.dialogue_variance_weight)),
            33 => Some(f64::from(self.dialogue.dialogue_coherence_weight)),
            34 => Some(f64::from(self.param_smoothers.safety_cap_db_smoother.target())),
            35 => Some(if self.params.low_latency { 1.0 } else { 0.0 }),
            36 => Some(self.frequency_resolution_index() as f64),
            37 => Some(if self.params.bypass_decorrelation {
                1.0
            } else {
                0.0
            }),
            38 => Some(if self.params.bypass_transient_detection {
                1.0
            } else {
                0.0
            }),
            39 => Some(if self.params.bypass_all_processing {
                1.0
            } else {
                0.0
            }),
            40 => Some(if self.ml.enable_ml_detection {
                1.0
            } else {
                0.0
            }),
            41 => Some(if self.spectral.multi_source_extraction {
                1.0
            } else {
                0.0
            }),
            42 => Some(f64::from(self.spectral.multi_source_threshold)),
            43 => Some(if self.core.binaural_preview { 1.0 } else { 0.0 }),
            44 => Some(if self.safety.auto_gain_enabled {
                1.0
            } else {
                0.0
            }),
            45 => Some(f64::from(self.safety.auto_gain_max_db)),
            46 => Some(f64::from(self.safety.auto_gain_smoothing_ms)),
            47 => Some(if self.height.bypass_heights { 1.0 } else { 0.0 }),
            48 => Some(match self.multichannel_params.bass_mode {
                SurroundBassMode::Off => 0.0,
                SurroundBassMode::Derived => 1.0,
                SurroundBassMode::Managed => 2.0,
            }),
            49 => Some(f64::from(self.multichannel_params.bass_cutoff_hz)),
            50 => Some(f64::from(self.multichannel_params.bass_gain_db)),
            51 => Some(f64::from(self.multichannel_params.lfe_playback_gain_db)),
            52 => Some(if self.multichannel_params.combine_input_lfe {
                1.0
            } else {
                0.0
            }),
            53..=59 => Some(
                if self.multichannel_params.source_mask() & (1 << (index - 53)) != 0 {
                    1.0
                } else {
                    0.0
                },
            ),
            60 => Some(self.multichannel_params.input_format_index() as f64),
            61 => Some(if self.multichannel_params.bypass_surround {
                1.0
            } else {
                0.0
            }),
            _ => None,
        }
    }

    /// Set the f64 value of parameter at PARAMS index.
    /// Order must match `params::PARAMS` exactly.
    /// NOTE: This sets the raw field only -- side effects are handled in `set_parameter`.
    pub(super) fn set_param_value(&mut self, index: usize, value: f64) {
        if Self::is_gain_clock_parameter(index)
            && self.param_value(index) != Some(f64::from(UP[index].clamp_f64(value) as f32))
        {
            // Account for the old target through the exact accepted source
            // position before a sub-hop retarget. Repeated snapshots do nothing.
            self.flush_gain_clock();
        }
        if index == 34
            && self.param_value(index) != Some(f64::from(UP[index].clamp_f64(value) as f32))
        {
            self.flush_safety_clock();
        }
        if Self::is_table_clock_parameter(index)
            && self.param_value(index) != Some(f64::from(UP[index].clamp_f64(value) as f32))
        {
            self.flush_table_clock();
        }
        match index {
            // 0 => speaker_config -- handled as side effect in set_parameter
            0 => {} // no-op, side effect handles this
            1 => self
                .gains
                .gain_front_direct
                .set_target(UP[1].clamp_f64(value) as f32),
            2 => self
                .gains
                .gain_front_ambient
                .set_target(UP[2].clamp_f64(value) as f32),
            3 => self
                .gains
                .gain_rear_ambient
                .set_target(UP[3].clamp_f64(value) as f32),
            4 => {
                self.height.requested_height_gain = UP[4].clamp_f64(value) as f32;
                self.height
                    .height_gain
                    .set_target(if self.height.bypass_heights {
                        0.0
                    } else {
                        self.height.requested_height_gain
                    });
            }
            5 => self
                .gains
                .lfe_gain
                .set_target(UP[5].clamp_f64(value) as f32),
            6 => self
                .param_smoothers
                .lfe_cutoff_hz_smoother
                .set_target(value as f32),
            7 => self.subharmonic.enable_subharmonic_synth = UP[7].clamp_f64(value) > 0.5,
            8 => self
                .subharmonic
                .subharmonic_gain
                .set_target(UP[8].clamp_f64(value) as f32),
            9 => self.subharmonic.subharmonic_freq_hz = UP[9].clamp_f64(value) as f32,
            10 => self.subharmonic.subharmonic_attack_ms = UP[10].clamp_f64(value) as f32,
            11 => self.subharmonic.subharmonic_release_ms = UP[11].clamp_f64(value) as f32,
            12 => self
                .gains
                .stereo_width
                .set_target(UP[12].clamp_f64(value) as f32),
            13 => self
                .gains
                .center_spread
                .set_target(UP[13].clamp_f64(value) as f32),
            14 => self
                .param_smoothers
                .bandpass_hz_smoother
                .set_target(value as f32),
            15 => self.params.enable_hr_direct = UP[15].clamp_f64(value) > 0.5,
            16 => self
                .gains
                .hr_sharpen
                .set_target(UP[16].clamp_f64(value) as f32),
            17 => self
                .surround
                .ambient_boost
                .set_target(UP[17].clamp_f64(value) as f32),
            18 => self.decorrelation.decorrelation_mode = UP[18].clamp_f64(value) as usize,
            19 => self.decorrelation.decorrelation_lfo_rate_hz = UP[19].clamp_f64(value) as f32,
            20 => self.decorrelation.velvet_noise_duration_ms = UP[20].clamp_f64(value) as f32,
            21 => self.decorrelation.velvet_noise_density = UP[21].clamp_f64(value) as f32,
            22 => self
                .param_smoothers
                .height_hf_cap_hz_smoother
                .set_target(value as f32),
            23 => self
                .height
                .height_transient_reduction
                .set_target(value as f32),
            24 => self
                .height
                .height_direct_leak
                .set_target(UP[24].clamp_f64(value) as f32),
            25 => self
                .surround
                .surround_direct_bleed
                .set_target(UP[25].clamp_f64(value) as f32),
            26 => self
                .surround
                .rear_ambient_boost
                .set_target(UP[26].clamp_f64(value) as f32),
            27 => self
                .surround
                .rear_late_reflection
                .set_target(UP[27].clamp_f64(value) as f32),
            28 => self
                .dialogue
                .dialogue_weight
                .set_target(UP[28].clamp_f64(value) as f32),
            29 => {
                self.dialogue.voice_freq_min_hz =
                    (value as f32).min(self.dialogue.voice_freq_max_hz);
            }
            30 => {
                self.dialogue.voice_freq_max_hz =
                    (value as f32).max(self.dialogue.voice_freq_min_hz);
            }
            31 => self.dialogue.dialogue_centroid_weight = UP[31].clamp_f64(value) as f32,
            32 => self.dialogue.dialogue_variance_weight = UP[32].clamp_f64(value) as f32,
            33 => self.dialogue.dialogue_coherence_weight = UP[33].clamp_f64(value) as f32,
            34 => self
                .param_smoothers
                .safety_cap_db_smoother
                .set_target(value as f32),
            35 => self.params.low_latency = UP[35].clamp_f64(value) > 0.5,
            36 => {
                self.params.frequency_resolution =
                    Self::frequency_resolution_from_index(value as usize).to_string();
                self.params.cached_analysis_smoothing_scale =
                    Self::compute_analysis_smoothing_scale(
                        &self.params.frequency_resolution,
                        self.core.fft_size,
                    );
            }
            37 => self.params.bypass_decorrelation = UP[37].clamp_f64(value) > 0.5,
            38 => self.params.bypass_transient_detection = UP[38].clamp_f64(value) > 0.5,
            39 => self.params.bypass_all_processing = UP[39].clamp_f64(value) > 0.5,
            40 => self.ml.enable_ml_detection = UP[40].clamp_f64(value) > 0.5,
            41 => self.spectral.multi_source_extraction = UP[41].clamp_f64(value) > 0.5,
            42 => self.spectral.multi_source_threshold = UP[42].clamp_f64(value) as f32,
            43 => self.core.binaural_preview = UP[43].clamp_f64(value) > 0.5,
            44 => self.safety.auto_gain_enabled = UP[44].clamp_f64(value) > 0.5,
            45 => self.safety.auto_gain_max_db = UP[45].clamp_f64(value) as f32,
            46 => self.safety.auto_gain_smoothing_ms = UP[46].clamp_f64(value) as f32,
            47 => {
                self.height.bypass_heights = UP[47].clamp_f64(value) > 0.5;
                self.height
                    .height_gain
                    .set_target(if self.height.bypass_heights {
                        0.0
                    } else {
                        self.height.requested_height_gain
                    });
            }
            61 => self.multichannel_params.bypass_surround = UP[61].clamp_f64(value) > 0.5,
            _ => {}
        }
    }

    pub(super) fn rebuild_cached_parameters(&mut self) {
        self.core.cached_parameters = param_bridge::build_parameters(UP, |i| self.param_value(i));
    }

    /// Creates an upmixer from validated configuration parameters.
    ///
    /// # Panics
    /// Panics if the surround layout or bass routing is invalid.
    #[must_use]
    pub fn from_params(params: UpmixerPluginParams) -> Self {
        Self::try_from_params(params).expect("valid upmixer configuration")
    }

    /// Creates an upmixer and validates explicit surround routing.
    ///
    /// # Errors
    /// Returns an error if a surround layout or bass routing is invalid.
    pub fn try_from_params(params: UpmixerPluginParams) -> PluginResult<Self> {
        if params.multichannel.input_layout.is_none() {
            if params.multichannel.bass_mode != SurroundBassMode::Off {
                return Err("surround bass routing requires a surround input layout".into());
            }
            return Ok(Self::from_stereo_params(params));
        }
        if params.core.binaural_preview {
            return Err("binaural preview is not supported for surround input".into());
        }
        if params.output.auto_gain_enabled || params.subharmonic.enable_subharmonic_synth {
            return Err(
                "auto gain and subharmonic synthesis are not supported for surround input".into(),
            );
        }
        let config = get_speaker_config(&params.core.speaker_config)
            .ok_or_else(|| format!("invalid speaker config: {}", params.core.speaker_config))?;
        let output = ChannelLayout::from_speaker_config(config)?;
        let processor = SurroundProcessor::from_params(&output, params.clone(), 44_100.0)?;
        let mut plugin = Self::from_stereo_params(params);
        plugin.surround_processor = Some(Box::new(processor));
        Ok(plugin)
    }

    fn from_stereo_params(params: UpmixerPluginParams) -> Self {
        // Low-latency mode halves the FFT size from 2048 to 1024 (21ms vs 43ms at 48kHz).
        // If the user explicitly set a custom fft_size, low_latency overrides it.
        // Preserve upward rounding while ensuring the half-overlap hop is nonzero.
        let fft_size = if params.core.low_latency {
            1024
        } else {
            params.core.fft_size.max(MIN_FFT_SIZE).next_power_of_two()
        };
        // Factory JSON can contain independently valid crossover values whose pair is invalid.
        // Preserve the requested LFE cutoff and clamp the upmix boundary to a safe transition.
        let lfe_cutoff_hz = params.core.lfe_cutoff_hz.clamp(20.0, 180.0);
        let bandpass_hz = params
            .core
            .bandpass_hz
            .clamp((lfe_cutoff_hz + 1.0).max(150.0), 350.0);
        let mut plugin = Self::new(
            fft_size,
            &params.core.speaker_config,
            params.gains.gain_front_direct,
            params.gains.gain_front_ambient,
            params.gains.gain_rear_ambient,
            lfe_cutoff_hz,
            params.gains.stereo_width,
            bandpass_hz,
            params.height.height_gain,
            params.gains.lfe_gain,
            params.subharmonic.enable_subharmonic_synth,
            params.subharmonic.subharmonic_gain,
        );
        plugin
            .gains
            .center_spread
            .set_target(params.gains.center_spread.clamp(0.0, 1.0));
        plugin.params.enable_hr_direct = params.core.enable_hr_direct;
        plugin.hr_state.hr_direct_envelope = if params.core.enable_hr_direct {
            1.0
        } else {
            0.0
        };
        plugin
            .gains
            .hr_sharpen
            .set_target(params.gains.hr_sharpen.clamp(0.0, 1.0));
        plugin.safety.safety_cap_db = params.core.safety_cap_db.max(0.0);
        plugin
            .param_smoothers
            .safety_cap_db_smoother
            .set_target(params.core.safety_cap_db.max(0.0));
        plugin.update_safety_cap_cache();
        plugin.safety.final_cap_db = f64::from(plugin.safety.safety_cap_db);
        plugin.safety.final_cap_cached_db = plugin.safety.final_cap_db;
        plugin.safety.final_cap_linear = plugin.safety.safety_cap_linear;
        plugin.decorrelation.decorrelation_mode = params.decorrelation.decorrelation_mode;

        // Sub-harmonic synthesis parameters
        plugin.subharmonic.subharmonic_freq_hz =
            params.subharmonic.subharmonic_freq_hz.clamp(20.0, 80.0);
        plugin.subharmonic.subharmonic_attack_ms =
            params.subharmonic.subharmonic_attack_ms.clamp(1.0, 100.0);
        plugin.subharmonic.subharmonic_release_ms =
            params.subharmonic.subharmonic_release_ms.clamp(10.0, 500.0);

        // Decorrelation parameters
        plugin.decorrelation.decorrelation_lfo_rate_hz = params
            .decorrelation
            .decorrelation_lfo_rate_hz
            .clamp(0.01, 1.0);
        plugin.decorrelation.velvet_noise_duration_ms = params
            .decorrelation
            .velvet_noise_duration_ms
            .clamp(10.0, 100.0);
        plugin.decorrelation.velvet_noise_density = params
            .decorrelation
            .velvet_noise_density
            .clamp(500.0, 5000.0);

        // Height channel parameters
        plugin.height.height_hf_cap_hz = params.height.height_hf_cap_hz.clamp(8000.0, 20000.0);
        plugin
            .param_smoothers
            .height_hf_cap_hz_smoother
            .set_target(params.height.height_hf_cap_hz.clamp(8000.0, 20000.0));
        plugin
            .height
            .height_transient_reduction
            .set_target(params.height.height_transient_reduction.clamp(0.0, 1.0));
        plugin
            .height
            .height_direct_leak
            .set_target(params.height.height_direct_leak.clamp(0.0, 0.5));

        // Surround routing parameters
        plugin
            .surround
            .surround_direct_bleed
            .set_target(params.surround.surround_direct_bleed.clamp(0.0, 1.0));
        plugin
            .surround
            .rear_ambient_boost
            .set_target(params.surround.rear_ambient_boost.clamp(1.0, 3.0));
        plugin
            .surround
            .rear_late_reflection
            .set_target(params.surround.rear_late_reflection.clamp(0.0, 0.5));

        // Ambient/coherence parameters
        plugin
            .surround
            .ambient_boost
            .set_target(params.surround.ambient_boost.clamp(0.5, 2.0));

        // Dialogue detection parameters
        plugin
            .dialogue
            .dialogue_weight
            .set_target(params.dialogue.dialogue_weight.clamp(0.0, 1.0));
        plugin.dialogue.voice_freq_min_hz = params.dialogue.voice_freq_min_hz.clamp(200.0, 800.0);
        plugin.dialogue.voice_freq_max_hz = params.dialogue.voice_freq_max_hz.clamp(2000.0, 5000.0);

        // Dialogue detection sub-weights
        plugin.dialogue.dialogue_centroid_weight =
            params.dialogue.dialogue_centroid_weight.clamp(0.0, 1.0);
        plugin.dialogue.dialogue_variance_weight =
            params.dialogue.dialogue_variance_weight.clamp(0.0, 1.0);
        plugin.dialogue.dialogue_coherence_weight =
            params.dialogue.dialogue_coherence_weight.clamp(0.0, 1.0);

        // ML vocal detection parameters
        plugin.ml.enable_ml_detection = params.ml.enable_ml_detection;
        plugin.ml.ml_model_path = params.ml.ml_model_path;

        // Low-latency mode
        plugin.params.low_latency = params.core.low_latency;

        // Diagnostic bypass parameters
        plugin.params.bypass_decorrelation = params.bypass.bypass_decorrelation;
        plugin.params.bypass_transient_detection = params.bypass.bypass_transient_detection;
        plugin.params.bypass_all_processing = params.bypass.bypass_all_processing;
        plugin.height.bypass_heights = params.multichannel.bypass_heights;
        if plugin.height.bypass_heights {
            plugin.height.height_gain.reset(0.0);
        }
        *plugin.multichannel_params = params.multichannel;

        // Frequency resolution (canonicalized for analyzer band selection)
        plugin.params.frequency_resolution =
            Self::canonical_frequency_resolution(&params.core.frequency_resolution).to_string();
        plugin.spectral.multi_source_extraction = params.spectral.multi_source_extraction;
        plugin.spectral.multi_source_threshold = params.spectral.multi_source_threshold;
        plugin.core.binaural_preview = params.core.binaural_preview;
        plugin.safety.auto_gain_enabled = params.output.auto_gain_enabled;
        plugin.safety.auto_gain_max_db = params.output.auto_gain_max_db;
        plugin.safety.auto_gain_smoothing_ms = params.output.auto_gain_smoothing_ms;
        if let Some(auto_gain) = &mut plugin.safety.auto_gain {
            auto_gain.set_enabled(plugin.safety.auto_gain_enabled);
            auto_gain.set_max_gain_db(plugin.safety.auto_gain_max_db);
            auto_gain.set_smoothing_ms(plugin.safety.auto_gain_smoothing_ms);
        }

        plugin.rebuild_cached_parameters();
        plugin
    }

    /// Reallocate all FFT-size-dependent buffers and reset STFT state.
    /// Called when `low_latency` is toggled at runtime.
    /// This will cause a brief audio glitch (~20-40ms) as the ring buffers are drained.
    pub(super) fn resize_fft(&mut self, new_fft_size: usize) {
        debug_assert!(new_fft_size.is_power_of_two());
        let old_fft_size = self.core.fft_size;
        if new_fft_size == old_fft_size {
            return;
        }

        self.core.fft_size = new_fft_size;
        self.core.hop_size = new_fft_size / 2;
        self.drain = UpmixerDrain::new(self.core.hop_size, self.core.num_output_channels);
        self.safety.auto_gain_reference = vec![0.0; new_fft_size.max(self.fft.hr_fft_size) * 2];
        self.safety.auto_gain_reference_position = 0;

        // Recreate FFT planners
        let mut planner = RealFftPlanner::<f32>::new();
        self.fft.fft_forward = planner.plan_fft_forward(new_fft_size);
        self.fft.fft_inverse = planner.plan_fft_inverse(new_fft_size);
        self.fft.prepare_scratch();

        self.main_buffers.window = periodic_sqrt_hann_window(new_fft_size);

        let spectrum_size = new_fft_size / 2 + 1;
        let zero_complex = Complex::new(0.0, 0.0);
        let nch = self.core.num_output_channels;

        // Buffers sized to fft_size
        self.main_buffers.time_domain_left = vec![0.0; new_fft_size];
        self.main_buffers.time_domain_right = vec![0.0; new_fft_size];
        self.output.output_block = vec![0.0; new_fft_size * nch];
        self.main_buffers.time_out_channels = vec![vec![0.0; new_fft_size]; nch];

        // Buffers sized to spectrum_size
        self.panning.pending_spectra = vec![vec![zero_complex; spectrum_size]; nch];
        self.panning.direct_with_center_left = vec![zero_complex; spectrum_size];
        self.panning.direct_with_center_right = vec![zero_complex; spectrum_size];
        self.main_buffers.freq_domain_left = vec![zero_complex; spectrum_size];
        self.main_buffers.freq_domain_right = vec![zero_complex; spectrum_size];
        self.main_buffers.direct = vec![zero_complex; spectrum_size];
        self.main_buffers.direct_left = vec![zero_complex; spectrum_size];
        self.main_buffers.direct_right = vec![zero_complex; spectrum_size];
        self.main_buffers.ambient_left = vec![zero_complex; spectrum_size];
        self.main_buffers.ambient_right = vec![zero_complex; spectrum_size];
        self.main_buffers.lfe = vec![zero_complex; spectrum_size];
        self.main_buffers.temp_freq_out = vec![zero_complex; spectrum_size];
        self.decorrelation.decorrelation_filter_left = vec![zero_complex; spectrum_size];
        self.decorrelation.decorrelation_filter_right = vec![zero_complex; spectrum_size];
        self.spectral.lfe_low_gains = vec![Complex::new(1.0, 0.0); spectrum_size];
        self.spectral.mains_high_gains = vec![Complex::new(1.0, 0.0); spectrum_size];
        self.height.height_band_gains = vec![frequency_domain::HEIGHT_MASK_FLOOR; spectrum_size];
        self.height.height_band_gains_prev =
            vec![frequency_domain::HEIGHT_MASK_FLOOR; spectrum_size];
        self.height.height_band_gains_temp = vec![0.0; spectrum_size];
        self.height.height_freq_weights = vec![0.0; spectrum_size];
        self.hr_state.prev_power_spectrum = vec![0.0; spectrum_size];
        self.height.height_prev_magnitude = vec![0.0; spectrum_size];
        self.height.height_flux_gate = vec![0.0; spectrum_size];
        self.decorrelation.blended_decorrelation_filters =
            vec![vec![Complex::new(1.0, 0.0); spectrum_size]; nch];
        self.decorrelation.prev_decorrelation_strength = -1.0; // Force recompute on next process()
        self.spectral.direct2 = vec![zero_complex; spectrum_size];
        self.spectral.direct2_doa_per_bin = vec![0.0; spectrum_size];

        // Buffers sized to fft_size * 2 (stereo interleaved)
        self.main_buffers.input_buffer = vec![0.0; new_fft_size * 2];
        self.main_buffers.temp_input_block = vec![0.0; new_fft_size * 2];

        // Ring buffer (fft_size * 4 frames)
        let accumulator_frames = new_fft_size.max(self.fft.hr_fft_size) * 4;
        self.output.output_accumulator = vec![0.0; accumulator_frames * nch];
        self.output.hr_mix_gains = vec![0.0; accumulator_frames];
        self.output.output_accumulator_mask = accumulator_frames - 1;

        // HR-path buffers that depend on main fft_size
        let hop_size = self.core.hop_size;
        let hr_fft_size = self.fft.hr_fft_size;
        self.hr_buffers.hr_delay_temp = vec![0.0; new_fft_size * 2];
        self.hr_buffers.hr_delay_buffer =
            vec![0.0; hr_delay_buffer_len(new_fft_size, hop_size, hr_fft_size)];
        self.hr_buffers.hr_delay_cursor = 0;
        let hr_source_startup_discard_frames =
            hr_fft_size / 2 + self.hr_buffers.hr_delay_buffer.len() / 2;
        let hr_accumulator_frames = new_fft_size.max(hr_fft_size) * 4;
        self.hr_buffers.hr_output_accumulator = vec![0.0; hr_accumulator_frames * nch];
        self.hr_buffers.hr_output_accumulator_mask = hr_accumulator_frames - 1;
        self.hr_buffers.hr_output_source_tags = vec![u64::MAX; hr_accumulator_frames];

        // Reset all STFT state counters
        self.main_buffers.input_buffer_fill = self.core.hop_size * 2;
        self.output.startup_discard_remaining = self.core.hop_size;
        self.output.output_accumulator_fill = 0;
        self.output.next_add_position = 0;
        self.output.output_read_position = 0;
        self.hr_buffers.hr_input_buffer_fill = self.fft.hr_fft_size;
        self.hr_buffers.hr_startup_discard_remaining = hr_source_startup_discard_frames;
        self.hr_buffers.hr_output_accumulator_fill = 0;
        self.hr_buffers.hr_next_add_position = 0;
        self.hr_buffers.hr_output_read_position = 0;
        self.hr_buffers.hr_next_add_source_frame = -(hr_source_startup_discard_frames as i64);
        self.hr_buffers.hr_input_active = false;
        self.output.source_read_position = 0;
        self.output.accepted_input_frames = 0;
        self.output.main_next_add_source_frame = -(self.core.hop_size as i64);
        self.output.hr_gain_resume_source_frame = 0;
        self.core.latency_filled = 0;
        self.core.startup_padding_remaining = new_fft_size.max(hr_fft_size);

        // Re-initialize all derived state (ERB bands, decorrelation filters, crossover
        // gains, bin caches, smoothers, MFCC, etc.)
        let _ = self.initialize(self.core.sample_rate);

        self.rebuild_cached_parameters();
    }

    /// Try to start the ML inference thread if enabled and model path is set.
    /// Logs a warning and falls back to heuristic if it fails.
    #[cfg(feature = "onnx")]
    pub(super) fn try_start_ml_inference(&mut self) {
        // Shut down any existing handle first
        self.ml.ml_inference_handle = None;

        if !self.ml.enable_ml_detection || self.ml.ml_model_path.is_empty() {
            return;
        }

        match super::ml_inference::MlInferenceHandle::new(&self.ml.ml_model_path) {
            Ok(handle) => {
                log::info!(
                    "ML vocal detection started with model: {}",
                    self.ml.ml_model_path
                );
                self.ml.ml_inference_handle = Some(handle);
            }
            Err(e) => {
                log::warn!(
                    "Failed to start ML vocal detection, falling back to heuristic: {}",
                    e
                );
                self.ml.ml_inference_handle = None;
            }
        }
    }

    #[cfg(not(feature = "onnx"))]
    #[expect(
        clippy::unused_self,
        reason = "stub keeps the signature of the onnx-feature counterpart, which uses self"
    )]
    pub(super) fn try_start_ml_inference(&mut self) {
        // ONNX runtime not available — ML vocal detection disabled
    }

    #[cfg(feature = "onnx")]
    pub(super) fn try_ml_inference(&mut self) -> Option<f32> {
        if self.ml.enable_ml_detection
            && self.ml.ml_inference_handle.is_some()
            && let Some(ref mut extractor) = self.ml.mfcc_extractor
        {
            let features = *extractor.compute(
                &self.main_buffers.freq_domain_left,
                &self.main_buffers.freq_domain_right,
            );
            if let Some(ref mut handle) = self.ml.ml_inference_handle {
                handle.send_features(&features);
                return handle.read_v_prob();
            }
        }
        None
    }

    #[cfg(not(feature = "onnx"))]
    #[expect(
        clippy::unused_self,
        reason = "stub keeps the signature of the onnx-feature counterpart, which uses self"
    )]
    pub(super) fn try_ml_inference(&mut self) -> Option<f32> {
        None
    }
}

impl Plugin for UpmixerPlugin {
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn guarantees_identity_frame_geometry(&self) -> bool {
        // WOLA startup is emitted as silence; every accepted frame has output.
        true
    }

    fn tail_length(&self) -> sotf_host::plugin::TailLength {
        if let Some(processor) = &self.surround_processor {
            return processor.tail_length();
        }
        if self.params.bypass_all_processing {
            return sotf_host::plugin::TailLength::Finite(0);
        }
        if self.subharmonic.enable_subharmonic_synth
            || self.subharmonic.subharmonic_envelope > 0.0
            || self.subharmonic.subharmonic_amp_envelope > 0.0
        {
            // The oscillator drain has a render cap, not proven finite silence.
            return sotf_host::plugin::TailLength::Unknown;
        }
        sotf_host::plugin::TailLength::Finite(self.drain_tail_frames() as u64)
    }

    fn info(&self) -> PluginInfo {
        let input = if self.surround_processor.is_some() {
            "Surround"
        } else {
            "Stereo"
        };
        PluginInfo::new(
            format!("{input} to {} Upmixer", self.core.speaker_config.name),
            "2.1.0",
            "SotF",
        )
        .with_description(format!(
            "Converts {input} to {} using FFT-based direct/ambient processing",
            self.core.speaker_config.name
        ))
    }

    fn input_channels(&self) -> usize {
        self.surround_processor
            .as_ref()
            .map_or(2, |processor| processor.input_channels())
    }

    fn output_channels(&self) -> usize {
        self.surround_processor.as_ref().map_or_else(
            || self.effective_output_channels(),
            |processor| processor.output_channels(),
        )
    }

    fn compile_metadata(&self) -> PluginCompileMetadata {
        PluginCompileMetadata::nonlinear(PluginCostClass::Fft, None, self.latency_samples(), true)
    }

    fn parameters(&self) -> Vec<sotf_host::parameters::Parameter> {
        self.core.cached_parameters.clone()
    }

    fn set_parameter(&mut self, id: ParameterId, value: ParameterValue) -> PluginResult<()> {
        if matches!(
            id.as_str(),
            "bass_mode"
                | "bass_cutoff_hz"
                | "bass_gain_db"
                | "lfe_playback_gain_db"
                | "combine_input_lfe"
                | "bass_source_front_left"
                | "bass_source_front_right"
                | "bass_source_center"
                | "bass_source_side_left"
                | "bass_source_side_right"
                | "bass_source_back_left"
                | "bass_source_back_right"
                | "input_format"
        ) {
            if self.get_parameter(&id).as_ref() == Some(&value) {
                return Ok(());
            }
            return Err("changing surround bass settings requires a new plugin instance".into());
        }
        if let Some(result) = self.preflight_surround_parameter(id.as_str(), &value) {
            return result.map_err(|error| error.message().to_string());
        }
        if self.drain.remaining.is_some() {
            return Err("Upmixer: reset before changing parameters after drain".into());
        }
        // ml_model_path is not in PARAMS — handle before param_bridge
        if id.as_str() == "ml_model_path" {
            let path = value
                .as_string()
                .ok_or_else(|| "ml_model_path must be a string".to_string())?;
            self.ml.ml_model_path = path.to_string();
            if self.ml.enable_ml_detection {
                self.try_start_ml_inference();
            }
            self.rebuild_cached_parameters();
            return Ok(());
        }

        // These controls form one crossover topology. Reject invalid targets before the
        // bridge mutates either smoother so failed automation is transactional.
        if id.as_str() == "lfe_cutoff_hz" {
            let candidate = value
                .as_float()
                .ok_or_else(|| "lfe_cutoff_hz must be a float".to_string())?;
            if candidate >= self.param_smoothers.bandpass_hz_smoother.target() {
                return Err("lfe_cutoff_hz must be below bandpass_hz".to_string());
            }
        } else if id.as_str() == "bandpass_hz" {
            let candidate = value
                .as_float()
                .ok_or_else(|| "bandpass_hz must be a float".to_string())?;
            if candidate <= self.param_smoothers.lfe_cutoff_hz_smoother.target() {
                return Err("bandpass_hz must be above lfe_cutoff_hz".to_string());
            }
        }
        let bypass_before = self.params.bypass_all_processing;
        let idx = param_bridge::set_parameter(UP, &id, &value, |i, v| self.set_param_value(i, v))?;
        let analysis_value = if self.surround_processor.is_some()
            && matches!(idx, 3 | 17..=33 | 36..=38 | 41 | 42)
        {
            param_bridge::get_parameter(UP, &id, |i| self.param_value(i))
        } else {
            None
        };
        if let Some(processor) = &mut self.surround_processor {
            match idx {
                4 => processor.set_height_gain(self.height.requested_height_gain)?,
                34 => processor
                    .set_height_safety_cap(self.param_smoothers.safety_cap_db_smoother.target()),
                39 | 61 => processor.set_bypass(
                    self.params.bypass_all_processing || self.multichannel_params.bypass_surround,
                ),
                47 => processor.set_height_bypass(self.height.bypass_heights),
                3 | 17..=33 | 36..=38 | 41 | 42 => {
                    let accepted =
                        analysis_value.expect("validated analysis parameter has a value");
                    processor.set_analysis_parameter(&id, &accepted)?;
                }
                _ => {}
            }
        }
        // Side effects based on PARAMS index
        match idx {
            0 => {
                // speaker_config: set_param_value is a no-op, handle config change here
                let config_idx = value
                    .as_int()
                    .ok_or_else(|| "speaker_config must be an integer".to_string())?;
                let config_id = SPEAKER_CONFIGS
                    .get(config_idx as usize)
                    .ok_or_else(|| "Invalid configuration index".to_string())?;
                self.rebuild_cached_parameters();
                return self.change_speaker_config(config_id);
            }
            9..=11 => self.recache_subharmonic_coeffs(), // subharmonic_freq/attack/release
            18 => {
                // decorrelation_mode: crossfade + regenerate filters
                std::mem::swap(
                    &mut self.decorrelation.prev_blended_filters_for_crossfade,
                    &mut self.decorrelation.blended_decorrelation_filters,
                );
                let spec_size = self.core.fft_size / 2 + 1;
                let num_ch = self.core.num_output_channels;
                if self.decorrelation.blended_decorrelation_filters.len() == num_ch {
                    for ch_filters in &mut self.decorrelation.blended_decorrelation_filters {
                        ch_filters.fill(Complex::new(1.0, 0.0));
                    }
                } else {
                    self.decorrelation.blended_decorrelation_filters =
                        vec![vec![Complex::new(1.0, 0.0); spec_size]; num_ch];
                }
                self.decorrelation.decorrelation_crossfade_remaining = 25;
                self.generate_decorrelation_filters();
                self.decorrelation.prev_decorrelation_strength = -1.0;
            }
            20
                // velvet_noise_duration_ms: regenerate if in velvet mode
                if self.decorrelation.decorrelation_mode == 0
                    && !self.params.bypass_decorrelation =>
            {
                self.generate_velvet_noise_decorrelators();
                self.decorrelation.prev_decorrelation_strength = -1.0;
            }
            21
                // velvet_noise_density: regenerate if in velvet mode
                if self.decorrelation.decorrelation_mode == 0
                    && !self.params.bypass_decorrelation =>
            {
                self.generate_velvet_noise_decorrelators();
                self.decorrelation.prev_decorrelation_strength = -1.0;
            }
            29 | 30 => self.recache_bin_indices(), // voice_freq_min/max_hz
            31..=33 => self.recache_dialogue_weights(), // dialogue sub-weights
            35 => {
                // low_latency: resize FFT
                let new_fft_size = if self.params.low_latency { 1024 } else { 2048 };
                self.resize_fft(new_fft_size);
            }
            36 => {
                self.reset_analysis_state_for_current_resolution();
            }
            37 => {
                // bypass_decorrelation: crossfade + regenerate filters
                std::mem::swap(
                    &mut self.decorrelation.prev_blended_filters_for_crossfade,
                    &mut self.decorrelation.blended_decorrelation_filters,
                );
                let spec_size = self.core.fft_size / 2 + 1;
                let num_ch = self.core.num_output_channels;
                if self.decorrelation.blended_decorrelation_filters.len() == num_ch {
                    for ch_filters in &mut self.decorrelation.blended_decorrelation_filters {
                        ch_filters.fill(Complex::new(1.0, 0.0));
                    }
                } else {
                    self.decorrelation.blended_decorrelation_filters =
                        vec![vec![Complex::new(1.0, 0.0); spec_size]; num_ch];
                }
                self.decorrelation.decorrelation_crossfade_remaining = 25;
                self.generate_decorrelation_filters();
                self.decorrelation.prev_decorrelation_strength = -1.0;
            }
            39 if self.params.bypass_all_processing != bypass_before
                && self.surround_processor.is_none() => self.reset(),
            40 => self.try_start_ml_inference(), // enable_ml_detection
            44 => {
                if self.safety.auto_gain_enabled {
                    self.ensure_auto_gain()?;
                }
                if let Some(auto_gain) = &mut self.safety.auto_gain {
                    auto_gain.set_enabled(self.safety.auto_gain_enabled);
                }
            }
            45 => {
                if let Some(auto_gain) = &mut self.safety.auto_gain {
                    auto_gain.set_max_gain_db(self.safety.auto_gain_max_db);
                }
            }
            46 => {
                if let Some(auto_gain) = &mut self.safety.auto_gain {
                    auto_gain.set_smoothing_ms(self.safety.auto_gain_smoothing_ms);
                }
            }
            _ => {}
        }
        if UP[idx].update_mode == sotf_host::param_specs::UpdateMode::Realtime
            || matches!(
                id.as_str(),
                "lfe_cutoff_hz" | "bandpass_hz" | "height_hf_cap_hz" | "bypass_all_processing"
            )
        {
            // The three filter targets and bypass leave metadata unchanged, as do
            // realtime controls. PARAMS and the cache share index order.
            // Refresh from accepted DSP state so coercion and clamping match.
            self.core.cached_parameters[idx].default_value =
                param_bridge::get_parameter(UP, &id, |i| self.param_value(i))
                    .expect("validated parameter has a value");
        } else {
            self.rebuild_cached_parameters();
        }
        Ok(())
    }

    fn get_parameter(&self, id: &ParameterId) -> Option<ParameterValue> {
        // ml_model_path is not in PARAMS, handle it manually
        if id.as_str() == "ml_model_path" {
            return Some(ParameterValue::String(self.ml.ml_model_path.clone()));
        }
        param_bridge::get_parameter(UP, id, |i| self.param_value(i))
    }

    fn initialize(&mut self, sample_rate: f64) -> PluginResult<()> {
        // The FFT geometry is fixed and every rate-dependent table is
        // bin-based, so any positive host rate activates; steering quality
        // outside the usual audio range is the host's choice, not an error.
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err(format!("Invalid sample rate: {sample_rate} Hz"));
        }

        if let Some(processor) = &mut self.surround_processor {
            processor.initialize(sample_rate)?;
            self.core.sample_rate = sample_rate;
            return Ok(());
        }

        self.flush_gain_clock();
        self.flush_table_clock();
        self.flush_safety_clock();
        self.core.sample_rate = sample_rate;

        // Calculate ERB bands
        self.calculate_erb_bands();

        // Resize state vectors based on number of bands
        let num_bands = self.steering.erb_bands.len();
        self.steering.steering_alphas = vec![0.15; num_bands];
        self.spectral.pca_cov_xx = vec![0.0; num_bands];
        self.spectral.pca_cov_yy = vec![0.0; num_bands];
        self.spectral.pca_cov_xy = vec![Complex::new(0.0, 0.0); num_bands];
        self.steering.coherence_instant = vec![0.0; num_bands];
        self.steering.smoothed_coherence = vec![0.0; num_bands];
        self.steering.smoothed_diffuseness = vec![0.0; num_bands];
        self.steering.diffuseness_initialized = vec![false; num_bands];
        self.steering.coherence_history = vec![[0.0; 5]; num_bands];
        self.steering.coherence_initialized = vec![false; num_bands];
        self.steering.coherence_history_idx = 0;

        // Initialize spectral flux buffers
        let spectrum_size = self.core.fft_size / 2 + 1;
        self.hr_state.prev_power_spectrum = vec![0.0; spectrum_size];
        self.hr_state.spectral_flux_smooth = 0.0;

        // Initialize height spectral flux gate buffers
        self.height.height_prev_magnitude = vec![0.0; spectrum_size];
        self.height.height_spectral_flux_smooth = 0.0;
        self.height.height_flux_gate = vec![0.15; spectrum_size]; // Start at floor value
        self.height
            .height_band_gains
            .fill(super::frequency_domain::HEIGHT_MASK_FLOOR);
        self.height
            .height_band_gains_prev
            .fill(super::frequency_domain::HEIGHT_MASK_FLOOR);
        self.height.height_band_gains_temp.fill(0.0);

        // Generate decorrelation filters
        self.generate_decorrelation_filters();

        // Generate per-channel decorrelation filters
        self.generate_per_channel_decorrelation_filters();

        // Pre-allocate blended decorrelation filters to avoid hot-path allocation
        let spectrum_size = self.core.fft_size / 2 + 1;
        self.decorrelation.blended_decorrelation_filters =
            vec![vec![Complex::new(1.0, 0.0); spectrum_size]; self.core.num_output_channels];
        self.decorrelation.prev_decorrelation_strength = -1.0; // Force recompute on first process()

        // Precompute LFO depth table (per-bin, depends on sample_rate/fft_size/bandpass/lfe cutoff)
        self.precompute_lfo_depth_table();

        // Precompute LR4 crossover gains for mains/LFE split
        self.update_crossover_gains();

        // Precompute height frequency weights (hf_ratio^0.7 per bin)
        self.precompute_height_freq_weights();

        // Update cached safety cap values
        self.update_safety_cap_cache();

        // Initialize smoothers
        let time_ms = 50.0;
        self.gains.gain_front_direct.set_time(time_ms, sample_rate);
        self.gains.gain_front_ambient.set_time(time_ms, sample_rate);
        self.gains.gain_rear_ambient.set_time(time_ms, sample_rate);
        self.height.height_gain.set_time(time_ms, sample_rate);
        self.gains.lfe_gain.set_time(time_ms, sample_rate);
        self.subharmonic
            .subharmonic_gain
            .set_time(time_ms, sample_rate);
        self.gains.stereo_width.set_time(time_ms, sample_rate);
        self.gains.center_spread.set_time(time_ms, sample_rate);
        self.surround.ambient_boost.set_time(time_ms, sample_rate);
        self.dialogue.dialogue_weight.set_time(time_ms, sample_rate);
        self.surround
            .surround_direct_bleed
            .set_time(time_ms, sample_rate);
        self.surround
            .rear_ambient_boost
            .set_time(time_ms, sample_rate);
        self.surround
            .rear_late_reflection
            .set_time(time_ms, sample_rate);
        self.height
            .height_direct_leak
            .set_time(time_ms, sample_rate);
        self.height
            .height_transient_reduction
            .set_time(time_ms, sample_rate);
        self.gains.hr_sharpen.set_time(time_ms, sample_rate);
        self.param_smoothers
            .lfe_cutoff_hz_smoother
            .set_time(time_ms, sample_rate);
        self.param_smoothers
            .bandpass_hz_smoother
            .set_time(time_ms, sample_rate);
        self.param_smoothers
            .height_hf_cap_hz_smoother
            .set_time(time_ms, sample_rate);
        self.param_smoothers
            .safety_cap_db_smoother
            .set_time(time_ms, sample_rate);

        (
            self.safety.final_cap_retention,
            self.safety.final_release_alpha,
        ) = super::output::safety_clock_coefficients(sample_rate);

        if let Some(auto_gain) = &mut self.safety.auto_gain {
            auto_gain.set_sample_rate(sample_rate)?;
        } else {
            self.ensure_auto_gain()?;
        }

        // Set FTZ/DAZ CPU flags once at initialization so the processing thread inherits
        // them for all subsequent process() calls. This avoids calling enable_ftz_daz()
        // on every block in the hot path.
        enable_ftz_daz();

        // Cache bin indices that depend on sample_rate and fft_size
        self.recache_bin_indices();

        // Cache sub-harmonic envelope coefficients that depend on sample_rate
        self.recache_subharmonic_coeffs();

        // Cache analysis smoothing scale to avoid allocating in the hot path.
        self.params.cached_analysis_smoothing_scale = Self::compute_analysis_smoothing_scale(
            &self.params.frequency_resolution,
            self.core.fft_size,
        );

        // Initialize MFCC extractor (needed if ML is toggled on later)
        #[cfg(feature = "onnx")]
        {
            self.ml.mfcc_extractor = Some(super::ml_features::MfccExtractor::new(
                sample_rate,
                self.core.fft_size,
            ));
        }

        // Start ML inference thread if enabled
        self.try_start_ml_inference();

        self.safety
            .auto_gain_reference
            .resize(self.output_latency_frames() * 2, 0.0);
        let target_delay = self.deferred_extra_frames();
        let target = f64::from(self.param_smoothers.safety_cap_db_smoother.target());
        self.safety.final_target_delay.resize(target_delay, target);
        self.reset();
        Ok(())
    }

    fn reset(&mut self) {
        if let Some(processor) = &mut self.surround_processor {
            processor.reset();
            return;
        }
        self.deferred_fft = DeferredFft::default();
        #[cfg(feature = "qa")]
        {
            self.source_masks.snapshot = crate::source_mask::SourceMaskSnapshot::default();
        }
        self.flush_gain_clock();
        self.flush_table_clock();
        self.flush_safety_clock();
        self.gains.clock_phase = 0;
        self.drain.reset();
        // Clear buffers
        // The first analysis window starts at -H. Its nonnegative half has
        // full weight at sample zero and overlaps the following window.
        self.main_buffers.input_buffer.fill(0.0);
        self.main_buffers.input_buffer_fill = self.core.hop_size * 2;
        self.output.startup_discard_remaining = self.core.hop_size;
        self.hr_buffers.hr_input_buffer_fill = self.fft.hr_fft_size;
        self.hr_buffers.hr_startup_discard_remaining = self.hr_source_startup_discard_frames();
        let zero = Complex::new(0.0, 0.0);

        // Clear real-valued time domain buffers
        self.main_buffers.time_domain_left.fill(0.0);
        self.main_buffers.time_domain_right.fill(0.0);
        self.hr_buffers.hr_time_domain_left.fill(0.0);
        self.hr_buffers.hr_time_domain_right.fill(0.0);

        // Clear complex frequency domain buffers
        for buf in &mut [
            &mut self.main_buffers.freq_domain_left,
            &mut self.main_buffers.freq_domain_right,
            &mut self.main_buffers.direct,
            &mut self.main_buffers.direct_left,
            &mut self.main_buffers.direct_right,
            &mut self.main_buffers.ambient_left,
            &mut self.main_buffers.ambient_right,
            &mut self.main_buffers.lfe,
            &mut self.hr_buffers.hr_freq_domain_left,
            &mut self.hr_buffers.hr_freq_domain_right,
        ]
        {
            buf.fill(zero);
        }

        // Clear output channels
        for channel_buf in &mut self.main_buffers.time_out_channels {
            channel_buf.fill(0.0);
        }

        // Clear HR output channels
        for channel_buf in &mut self.hr_buffers.hr_time_out_channels {
            channel_buf.fill(0.0);
        }

        self.output.output_accumulator.fill(0.0);
        self.output.hr_mix_gains.fill(0.0);
        self.output.output_accumulator_fill = 0;
        self.output.output_block.fill(0.0);
        self.output.next_add_position = 0;
        self.output.output_read_position = 0;
        self.output.source_read_position = 0;
        self.output.accepted_input_frames = 0;
        self.output.main_next_add_source_frame = -(self.core.hop_size as i64);
        self.output.hr_gain_resume_source_frame = 0;
        self.core.latency_filled = 0;
        self.core.startup_padding_remaining = self.output_latency_frames();

        // Clear HR input and temp blocks
        self.hr_buffers.hr_input_buffer.fill(0.0);
        self.hr_buffers.hr_temp_input_block.fill(0.0);
        self.hr_buffers.hr_delay_buffer.fill(0.0);
        self.hr_buffers.hr_delay_cursor = 0;

        self.hr_buffers.hr_output_accumulator.fill(0.0);
        self.hr_buffers.hr_output_accumulator_fill = 0;
        self.hr_buffers.hr_next_add_position = 0;
        self.hr_buffers.hr_output_read_position = 0;
        self.hr_buffers.hr_output_source_tags.fill(u64::MAX);
        self.hr_buffers.hr_next_add_source_frame =
            -(self.hr_source_startup_discard_frames() as i64);
        self.hr_buffers.hr_input_active = false;

        // Reset state vectors
        self.steering.steering_alphas.fill(0.15);
        self.spectral.pca_cov_xx.fill(0.0);
        self.spectral.pca_cov_yy.fill(0.0);
        self.spectral.pca_cov_xy.fill(Complex::new(0.0, 0.0));
        self.steering.coherence_instant.fill(0.0);
        self.steering.smoothed_coherence.fill(0.0);
        self.steering.smoothed_diffuseness.fill(0.0);
        self.steering.diffuseness_initialized.fill(false);
        self.hr_state.hr_transient_env = 0.0;
        self.hr_state.hr_energy_smooth = 0.0;
        self.hr_state.prev_power_spectrum.fill(0.0);
        self.hr_state.spectral_flux_smooth = 0.0;
        self.steering.doa_angle.fill(0.0);
        self.height.height_prev_magnitude.fill(0.0);
        self.height.height_spectral_flux_smooth = 0.0;
        self.height.height_flux_gate.fill(0.15);
        self.height.height_transient_env_slow = 0.0;
        self.dialogue.dialogue_spectral_centroid = 0.0;
        self.dialogue.dialogue_envelope_variance = 0.0;
        self.dialogue.dialogue_prev_rms = 0.0;
        self.dialogue.dialogue_probability = 0.0;
        self.dialogue.dialogue_spatial_control = 0.0;
        self.subharmonic.subharmonic_phase = 0.0;
        self.subharmonic.subharmonic_envelope = 0.0;
        self.subharmonic.subharmonic_amp_envelope = 0.0;
        self.decorrelation.decor_lfo_phase = 0.0;
        self.hr_state.prev_hr_scale = 0.0;
        self.steering.coherence_history_idx = 0;
        self.steering.coherence_history.fill([0.0; 5]);
        self.steering.coherence_initialized.fill(false);

        // Force recomputation of blended decorrelation filters
        self.decorrelation.prev_decorrelation_strength = -1.0;

        // Initialize height mask to floor value to avoid startup ramp artifact
        self.height
            .height_band_gains
            .fill(super::frequency_domain::HEIGHT_MASK_FLOOR);
        self.height
            .height_band_gains_prev
            .fill(super::frequency_domain::HEIGHT_MASK_FLOOR);
        self.height.height_band_gains_temp.fill(0.0);

        self.safety.prev_safety_scale = 1.0;
        self.safety.final_safety_scale = 1.0;
        self.safety.final_target_delay.fill(f64::from(
            self.param_smoothers.safety_cap_db_smoother.target(),
        ));
        self.safety.final_target_cursor = 0;
        self.safety.auto_gain_reference.fill(0.0);
        self.safety.auto_gain_reference_position = 0;
        if let Some(auto_gain) = &mut self.safety.auto_gain {
            auto_gain.reset();
        }

        // Reset MFCC extractor state
        #[cfg(feature = "onnx")]
        if let Some(ref mut extractor) = self.ml.mfcc_extractor {
            extractor.reset();
        }
        #[cfg(feature = "onnx")]
        if let Some(ref inference) = self.ml.ml_inference_handle {
            inference.reset();
        }
    }

    fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
    ) -> Result<usize, String> {
        if let Some(processor) = &mut self.surround_processor {
            return processor.process(input, output, context);
        }
        if context.num_frames > 0 && self.drain.remaining.is_some() {
            return Err("Upmixer: reset before processing input after drain".into());
        }
        let frames = self.process_stream(input, output, context)?;
        if context.num_frames > 0 {
            self.drain.has_input = true;
            let period = self.core.fft_size.max(self.fft.hr_fft_size);
            self.drain.input_phase =
                (self.drain.input_phase + context.num_frames % period) % period;
        }
        Ok(frames)
    }

    fn drain_output_frames_max(&self) -> usize {
        self.surround_processor
            .as_ref()
            .map_or(self.core.hop_size, |_processor| {
                SurroundProcessor::drain_output_frames_max()
            })
    }

    fn drain_call_bound(&self) -> Option<std::num::NonZeroU64> {
        if let Some(processor) = &self.surround_processor {
            processor.drain_call_bound()
        } else {
            self.drain_stream_call_bound()
        }
    }

    fn drain(
        &mut self,
        output: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<PluginDrainResult> {
        if let Some(processor) = &mut self.surround_processor {
            processor.drain(output, context)
        } else {
            self.drain_stream(output, context)
        }
    }

    fn latency_samples(&self) -> usize {
        if let Some(processor) = &self.surround_processor {
            processor.latency_samples()
        } else if self.params.bypass_all_processing {
            0
        } else {
            self.output_latency_frames()
        }
    }
}

impl UpmixerPlugin {
    fn advance_deferred_fft(&mut self) {
        let start = self.deferred_fft.next_channel;
        let end = (start + DEFERRED_CHANNELS_PER_STEP).min(self.core.num_output_channels);
        self.inverse_vbap_range(start, end);
        self.deferred_fft.next_channel = end;
        if end < self.core.num_output_channels {
            self.deferred_fft.until_next = DEFERRED_STEP_FRAMES;
            return;
        }

        let mut output_block = std::mem::take(&mut self.output.output_block);
        let controls = self
            .deferred_fft
            .controls
            .take()
            .expect("pending FFT controls");
        self.finish_fft_block(&mut output_block, controls);
        let mask = self.output.output_accumulator_mask;
        let nch = self.core.num_output_channels;
        let capacity = mask + 1;
        let position = self.output.next_add_position;
        let first_samples = self.core.fft_size.min(capacity - position) * nch;
        let first_start = position * nch;
        for (destination, source) in self.output.output_accumulator
            [first_start..first_start + first_samples]
            .iter_mut()
            .zip(&output_block[..first_samples])
        {
            *destination += *source;
        }
        let remaining_samples = output_block.len() - first_samples;
        for (destination, source) in self.output.output_accumulator[..remaining_samples]
            .iter_mut()
            .zip(&output_block[first_samples..])
        {
            *destination += *source;
        }
        self.output.output_block = output_block;
        self.output.next_add_position = (position + self.core.hop_size) & mask;
        self.output.main_next_add_source_frame += self.core.hop_size as i64;
        self.output.output_accumulator_fill += self.core.hop_size;
        self.core.latency_filled += self.core.hop_size;
        let discard = self
            .output
            .startup_discard_remaining
            .min(self.output.output_accumulator_fill);
        for frame in 0..discard {
            let offset = ((self.output.output_read_position + frame) & mask) * nch;
            self.output.output_accumulator[offset..offset + nch].fill(0.0);
        }
        self.output.output_read_position = (self.output.output_read_position + discard) & mask;
        self.output.output_accumulator_fill -= discard;
        self.output.startup_discard_remaining -= discard;
        let sub_frames = self.core.hop_size.saturating_sub(discard);
        if sub_frames > 0 {
            self.apply_subharmonic_synthesis_on_accumulator(
                (position + discard) & mask,
                sub_frames,
                controls,
            );
        }
        self.deferred_fft.active = false;
    }

    pub(super) fn process_stream(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
    ) -> Result<usize, String> {
        if self.deferred_fft_enabled() {
            self.process_stream_impl::<true>(input, output, context)
        } else {
            self.process_stream_impl::<false>(input, output, context)
        }
    }

    fn process_stream_impl<const DEFER: bool>(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
    ) -> Result<usize, String> {
        let n = context.num_frames;
        let out_nch = self.effective_output_channels();

        // Hosts may initialize and process on different threads. Set FTZ/DAZ on
        // the actual callback thread so synthesized denormals are suppressed at
        // their source without scanning every channel and output buffer.
        enable_ftz_daz();

        let input_samples = context.num_frames * 2;
        if input.len() != input_samples {
            return Err(format!(
                "Input size mismatch: expected {}, got {}",
                input_samples,
                input.len()
            ));
        }
        if input.iter().any(|sample| !sample.is_finite()) {
            return Err("Upmixer input contains a non-finite sample".to_string());
        }

        let output_samples = context.num_frames * out_nch;
        if output.len() != output_samples {
            return Err(format!(
                "Output size mismatch: expected {}, got {}",
                output_samples,
                output.len()
            ));
        }

        if context.num_frames == 0 {
            return Ok(0);
        }

        // Very short callbacks leave too little time per deferred step. Flush any
        // pending block and keep eager processing until reset, without changing PDC.
        let minimum_scheduled_frames = if self.core.sample_rate <= 96_000.0 {
            8
        } else if self.core.sample_rate <= 192_000.0 {
            16
        } else {
            32
        };
        if DEFER && context.num_frames < minimum_scheduled_frames {
            while self.deferred_fft.active {
                self.advance_deferred_fft();
            }
            self.deferred_fft.eager_for_small_callbacks = true;
        }

        // If bypass is enabled, just copy stereo input to output and return
        if self.params.bypass_all_processing {
            self.advance_analysis_clock(n);
            let num_frames = context.num_frames;
            for i in 0..num_frames {
                // Raw bypass is uncapped, but control time still passes.
                self.advance_final_safety_control::<false>();
                let left = input[i * 2];
                let right = input[i * 2 + 1];

                output[i * out_nch] = left; // FL
                if out_nch > 1 {
                    output[i * out_nch + 1] = right; // FR
                }
                for ch in 2..out_nch {
                    output[i * out_nch + ch] = 0.0;
                }
            }
            self.apply_auto_gain(input, output, num_frames, out_nch)?;
            flush_denormals_inplace(output);
            return Ok(context.num_frames);
        }

        // Initialize output buffer to zero
        output.fill(0.0);

        let mut input_pos = 0;
        let mut output_pos = 0;
        let mask = self.output.output_accumulator_mask;
        let nch = self.core.num_output_channels;

        while input_pos < context.num_frames || output_pos < context.num_frames {
            let mut made_progress = false;

            // Step 1: Fill input buffer if we have more input
            if input_pos < context.num_frames {
                let mut samples_to_copy = (input_samples - input_pos * 2)
                    .min(self.core.fft_size * 2 - self.main_buffers.input_buffer_fill);
                if DEFER && self.deferred_fft.active {
                    samples_to_copy = samples_to_copy.min(self.deferred_fft.until_next * 2);
                }

                if samples_to_copy > 0 {
                    made_progress = true;
                    let input_slice = &input[input_pos * 2..input_pos * 2 + samples_to_copy];

                    self.main_buffers.input_buffer[self.main_buffers.input_buffer_fill
                        ..self.main_buffers.input_buffer_fill + samples_to_copy]
                        .copy_from_slice(input_slice);

                    // Start and retire HR input on source boundaries, including
                    // an attack whose envelope is still zero before its first hop.
                    let hr_active =
                        self.params.enable_hr_direct || self.hr_state.hr_direct_envelope > 0.0;
                    // Keep the test-only pre-correction renderer's historical
                    // input scheduling intact for independent route comparisons.
                    #[cfg(test)]
                    let track_hr_timeline = !self.output.hr_use_pre_correction_mixer_for_test;
                    #[cfg(not(test))]
                    let track_hr_timeline = true;
                    if track_hr_timeline && hr_active && !self.hr_buffers.hr_input_active {
                        self.reset_hr_source_timeline(self.output.accepted_input_frames);
                    } else if !hr_active {
                        self.hr_buffers.hr_input_active = false;
                    }

                    // Also add to HR input buffer if HR is enabled.
                    // First pass input through the delay buffer to temporally align
                    // the HR path with the main path (compensates for the difference
                    // in OLA latency: main_latency - hr_latency).
                    if hr_active {
                        let delay_temp = &mut self.hr_buffers.hr_delay_temp[..samples_to_copy];
                        if self.hr_buffers.hr_delay_buffer.is_empty() {
                            delay_temp.copy_from_slice(input_slice);
                        } else {
                            for i in 0..samples_to_copy {
                                delay_temp[i] = self.hr_buffers.hr_delay_buffer
                                    [self.hr_buffers.hr_delay_cursor];
                                self.hr_buffers.hr_delay_buffer[self.hr_buffers.hr_delay_cursor] =
                                    input_slice[i];
                                self.hr_buffers.hr_delay_cursor += 1;
                                if self.hr_buffers.hr_delay_cursor
                                    >= self.hr_buffers.hr_delay_buffer.len()
                                {
                                    self.hr_buffers.hr_delay_cursor = 0;
                                }
                            }
                        }

                        let mut remaining_hr_samples = samples_to_copy;
                        let mut hr_input_offset = 0;

                        while remaining_hr_samples > 0 {
                            let hr_capacity =
                                self.fft.hr_fft_size * 2 - self.hr_buffers.hr_input_buffer_fill;
                            let hr_chunk = remaining_hr_samples.min(hr_capacity);

                            self.hr_buffers.hr_input_buffer[self.hr_buffers.hr_input_buffer_fill
                                ..self.hr_buffers.hr_input_buffer_fill + hr_chunk]
                                .copy_from_slice(
                                    &self.hr_buffers.hr_delay_temp
                                        [hr_input_offset..hr_input_offset + hr_chunk],
                                );

                            self.hr_buffers.hr_input_buffer_fill += hr_chunk;
                            hr_input_offset += hr_chunk;
                            remaining_hr_samples -= hr_chunk;
                            self.advance_analysis_clock(hr_chunk / 2);

                            // Process HR block if buffer is full
                            if self.hr_buffers.hr_input_buffer_fill >= self.fft.hr_fft_size * 2 {
                                // Copy to temp block
                                self.hr_buffers.hr_temp_input_block[..self.fft.hr_fft_size * 2]
                                    .copy_from_slice(
                                        &self.hr_buffers.hr_input_buffer
                                            [..self.fft.hr_fft_size * 2],
                                    );

                                // Temporary take
                                let temp_input =
                                    std::mem::take(&mut self.hr_buffers.hr_temp_input_block);
                                self.process_hr_block(&temp_input);
                                self.hr_buffers.hr_temp_input_block = temp_input;

                                // 50% overlap hop: hr_fft_size interleaved samples = hr_fft_size/2 frames
                                let hr_hop = self.fft.hr_fft_size;
                                let remaining = self.hr_buffers.hr_input_buffer_fill - hr_hop;
                                self.hr_buffers
                                    .hr_input_buffer
                                    .copy_within(hr_hop..self.hr_buffers.hr_input_buffer_fill, 0);
                                self.hr_buffers.hr_input_buffer_fill = remaining;
                            }
                        }
                    } else {
                        self.advance_analysis_clock(samples_to_copy / 2);
                    }

                    self.main_buffers.input_buffer_fill += samples_to_copy;
                    self.output.accepted_input_frames = self
                        .output
                        .accepted_input_frames
                        .saturating_add((samples_to_copy / 2) as u64);
                    input_pos += samples_to_copy / 2;
                    if DEFER && self.deferred_fft.active {
                        self.deferred_fft.until_next -= samples_to_copy / 2;
                        if self.deferred_fft.until_next == 0 {
                            self.advance_deferred_fft();
                        }
                    }
                }
            }

            // Step 2: Process FFT block if we have enough input
            while self.main_buffers.input_buffer_fill >= self.core.fft_size * 2 {
                made_progress = true;
                // Copy to temp buffer
                self.main_buffers.temp_input_block[..self.core.fft_size * 2]
                    .copy_from_slice(&self.main_buffers.input_buffer[..self.core.fft_size * 2]);

                // Clock the HR transition at the main analysis hop. Its prepared output
                // gains must not depend on the size of the host callback.
                {
                    let n = self.core.hop_size;
                    let hr_target = if self.params.enable_hr_direct {
                        1.0
                    } else {
                        0.0
                    };
                    // Express the old 0.1/0.05 per-1024-frame response as time
                    // constants, then advance by elapsed frames at the actual rate.
                    let time_seconds = if hr_target > self.hr_state.hr_direct_envelope {
                        0.202_5
                    } else {
                        0.415_9
                    };
                    let retention =
                        (-(n as f64) / (self.core.sample_rate * time_seconds)).exp() as f32;
                    self.hr_state.hr_direct_envelope =
                        hr_target + retention * (self.hr_state.hr_direct_envelope - hr_target);
                    if !self.params.enable_hr_direct && self.hr_state.hr_direct_envelope < 1e-4 {
                        self.hr_state.hr_direct_envelope = 0.0;
                    }
                }

                let temp_input = std::mem::take(&mut self.main_buffers.temp_input_block);
                if DEFER && !self.deferred_fft.eager_for_small_callbacks {
                    debug_assert!(!self.deferred_fft.active);
                    self.prepare_fft_spectra::<true>(&temp_input);
                    self.main_buffers.temp_input_block = temp_input;
                    self.prepare_hr_output_gains();
                    let controls = self.fft_block_controls();
                    self.deferred_fft = DeferredFft {
                        active: true,
                        eager_for_small_callbacks: false,
                        until_next: DEFERRED_STEP_FRAMES,
                        next_channel: 0,
                        controls: Some(controls),
                    };
                    let shift_amount = self.core.hop_size * 2;
                    self.main_buffers
                        .input_buffer
                        .copy_within(shift_amount..self.main_buffers.input_buffer_fill, 0);
                    self.main_buffers.input_buffer_fill -= shift_amount;
                    continue;
                }
                let mut output_block = std::mem::take(&mut self.output.output_block);
                self.process_fft_block(&temp_input, &mut output_block);

                self.main_buffers.temp_input_block = temp_input;
                // Guard: ensure the new block fits in the ring buffer before writing.
                // Ring capacity is 4*fft_size frames; each block adds hop_size frames.
                debug_assert!(
                    self.output.output_accumulator_fill + self.core.hop_size
                        <= self.output.output_accumulator_mask + 1,
                    "Main accumulator overflow: fill {} + hop {} > capacity {}",
                    self.output.output_accumulator_fill,
                    self.core.hop_size,
                    self.output.output_accumulator_mask + 1,
                );

                // The ring holds at least four FFT blocks, so at most one wrap is needed.
                let capacity = mask + 1;
                let position = self.output.next_add_position;
                let first_frames = self.core.fft_size.min(capacity - position);
                let first_samples = first_frames * nch;
                let first_start = position * nch;
                for (destination, source) in self.output.output_accumulator
                    [first_start..first_start + first_samples]
                    .iter_mut()
                    .zip(&output_block[..first_samples])
                {
                    *destination += *source;
                }
                let remaining_samples = output_block.len() - first_samples;
                for (destination, source) in self.output.output_accumulator[..remaining_samples]
                    .iter_mut()
                    .zip(&output_block[first_samples..])
                {
                    *destination += *source;
                }

                self.output.output_block = output_block;

                // Attach HR gain to the output timeline while its matching
                // main analysis is current, before any host-sized read.
                self.prepare_hr_output_gains();

                // Advance positions
                self.output.next_add_position =
                    (self.output.next_add_position + self.core.hop_size) & mask;
                self.output.main_next_add_source_frame += self.core.hop_size as i64;

                self.output.output_accumulator_fill += self.core.hop_size;
                self.core.latency_filled += self.core.hop_size;

                // The first prefixed window represents [-H, H). Its first H
                // samples precede the stream. Clear and skip them so the ring
                // timestamp zero still corresponds to the first real input.
                let discard = self
                    .output
                    .startup_discard_remaining
                    .min(self.output.output_accumulator_fill);
                for frame in 0..discard {
                    let offset = ((self.output.output_read_position + frame) & mask) * nch;
                    self.output.output_accumulator[offset..offset + nch].fill(0.0);
                }
                self.output.output_read_position =
                    (self.output.output_read_position + discard) & mask;
                self.output.output_accumulator_fill -= discard;
                self.output.startup_discard_remaining -= discard;
                let sub_frames = self.core.hop_size.saturating_sub(discard);
                if sub_frames > 0 {
                    let controls = self.fft_block_controls();
                    self.apply_subharmonic_synthesis_on_accumulator(
                        (position + discard) & mask,
                        sub_frames,
                        controls,
                    );
                }

                // Shift input buffer
                let shift_amount = self.core.hop_size * 2;
                self.main_buffers
                    .input_buffer
                    .copy_within(shift_amount..self.main_buffers.input_buffer_fill, 0);
                self.main_buffers.input_buffer_fill -= shift_amount;
            }

            // Step 3: Drain available output from ring buffer (flat interleaved).
            // Keep ingesting input after the caller's output buffer is full; otherwise
            // small host blocks can drop the unread tail of the input block and later
            // starve the OLA reservoir.
            if output_pos < context.num_frames {
                // The host's callback size is an output request, not proof that
                // all input frames in this callback have entered the analysis
                // path. Clock output only against accepted input credits so a
                // large padding remainder cannot drain audio early while this
                // loop is still ingesting the current callback.
                let remaining_output = context.num_frames - output_pos;
                let output_credit = if self.core.fft_size < self.fft.hr_fft_size {
                    let output_clock_position = self
                        .output_latency_frames()
                        .saturating_sub(self.core.startup_padding_remaining)
                        .saturating_add(
                            usize::try_from(self.output.source_read_position).unwrap_or(usize::MAX),
                        );
                    let accepted_output_credit = self
                        .output
                        .accepted_input_frames
                        .saturating_sub(output_clock_position as u64);
                    usize::try_from(accepted_output_credit)
                        .unwrap_or(usize::MAX)
                        .min(remaining_output)
                } else {
                    remaining_output
                };

                let mut credited_frames = output_credit;
                if credited_frames > 0 && self.core.startup_padding_remaining > 0 {
                    let frames_to_pad = self.core.startup_padding_remaining.min(credited_frames);
                    output_pos += frames_to_pad;
                    self.core.startup_padding_remaining -= frames_to_pad;
                    credited_frames -= frames_to_pad;
                    made_progress = true;
                }

                let frames_to_drain = if credited_frames > 0 {
                    self.output.output_accumulator_fill.min(credited_frames)
                } else {
                    0
                };

                if frames_to_drain > 0 {
                    let main_ring_start = self.output.output_read_position;
                    let source_start = self.output.source_read_position;
                    let source_aligned_hr = self.uses_hr_source_tags();
                    if source_aligned_hr {
                        self.validate_hr_source_alignment(
                            main_ring_start,
                            source_start,
                            frames_to_drain,
                        )?;
                    }
                    made_progress = true;
                    for i in 0..frames_to_drain {
                        let read_idx = (main_ring_start + i) & mask;
                        let acc_base = read_idx * nch;
                        let out_base = (output_pos + i) * out_nch;
                        if self.core.binaural_preview {
                            let (left, right) = self.fold_accumulator_frame_to_binaural(
                                &self.output.output_accumulator,
                                acc_base,
                            );
                            output[out_base] = left;
                            output[out_base + 1] = right;
                            for ch in 0..nch {
                                self.output.output_accumulator[acc_base + ch] = 0.0;
                            }
                        } else {
                            for ch in 0..nch {
                                output[out_base + ch] =
                                    self.output.output_accumulator[acc_base + ch];
                                // Clear after reading for next overlap-add cycle
                                self.output.output_accumulator[acc_base + ch] = 0.0;
                            }
                        }
                    }
                    self.output.output_read_position =
                        (self.output.output_read_position + frames_to_drain) & mask;
                    self.output.output_accumulator_fill -= frames_to_drain;

                    // Drain HR output and mix into the frames we just wrote
                    if source_aligned_hr {
                        self.mix_hr_output_source_aligned(
                            &mut output[output_pos * out_nch..],
                            main_ring_start,
                            source_start,
                            frames_to_drain,
                            out_nch,
                            self.core.binaural_preview,
                        );
                    } else if self.hr_state.hr_direct_envelope > 0.0 {
                        if self.core.binaural_preview {
                            self.mix_hr_output_binaural(
                                &mut output[output_pos * out_nch..],
                                frames_to_drain,
                            );
                        } else {
                            self.mix_hr_output(
                                &mut output[output_pos * out_nch..],
                                frames_to_drain,
                            );
                        }
                    } else if self.hr_buffers.hr_output_accumulator_fill > 0 {
                        // HR disabled: reset ring buffer state so no stale data lingers.
                        self.hr_buffers.hr_output_accumulator_fill = 0;
                        self.hr_buffers.hr_output_read_position = 0;
                        self.hr_buffers.hr_next_add_position = 0;
                    }

                    self.output.source_read_position = self
                        .output
                        .source_read_position
                        .saturating_add(frames_to_drain as u64);
                    output_pos += frames_to_drain;
                }
            }

            // Break if no progress is possible.
            if !made_progress {
                break;
            }
        }

        // Return actual number of frames written; startup latency is emitted as leading silence.
        if output_pos > 0 {
            // Prepared WOLA geometry emits one output for every accepted frame:
            // leading N zeros cover analysis startup, then ready hops cover the
            // remaining input clock. Preserve that clock for the source ring.
            debug_assert_eq!(output_pos, context.num_frames);
            self.apply_auto_gain(
                &input[..output_pos * 2],
                &mut output[..output_pos * out_nch],
                output_pos,
                out_nch,
            )?;
            self.apply_final_safety_cap_impl::<DEFER>(
                &mut output[..output_pos * out_nch],
                output_pos,
            );
        }
        Ok(output_pos)
    }
}

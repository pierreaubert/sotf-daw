use super::reflection_tracking::{GAIN_HOPS, ReflectionScene};
// Rust guideline compliant 2026-02-21
use super::angle_smoothing::{AngularSmoother, angular_delta};
pub use super::config::BinauralDecoderParams;
pub use super::error::BinauralError;
use super::head_tracking::{HeadRequests, run_head_worker};
pub use super::room::{Reflection, RoomModel};
use super::state::HrtfState;
use super::types::BinauralState;
use crate::params::PARAMS as BN;
use math_audio_dsp::rtpghi::RtpghiProcessor;
use plugins_spatial::validate_interleaved_io;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use rustfft::num_complex::Complex;
use sotf_host::param_bridge;
use sotf_host::parameters::{Parameter, ParameterId, ParameterValue};
use sotf_host::plugin::{
    Plugin, PluginCompileMetadata, PluginCostClass, PluginDrainResult, PluginInfo, PluginResult,
    ProcessContext,
};
use sotf_host::simd::{complex_mul_add_simd, enable_ftz_daz};
use sotf_host::smoothing::Smoother;
use sotf_host::sofa::load_sofa;
use sotf_host::speaker_config::{SpeakerConfig, get_speaker_config_by_channels};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread::JoinHandle;

#[derive(Clone)]
pub(super) struct BinauralConfig {
    pub(super) input_channels: usize,
    pub(super) fft_size: usize,
    pub(super) hop_size: usize,
    pub(super) sample_rate: f64,
    pub(super) hrtf_path: Option<PathBuf>,
    pub(super) speaker_config: &'static SpeakerConfig,
    pub(super) freq_size: usize,
    pub(super) srir_file: Option<PathBuf>,
    pub(super) room_model: RoomModel,
    pub(super) hrtf_database_dir: String,
    pub(super) head_width_cm: f32,
    pub(super) ear_height_cm: f32,
    pub(super) diffuse_field_eq: bool,
    pub(super) lfe_crossover: f32,
    pub(super) lfe_distance: f32,
    pub(super) lfe_level: f32,
    pub(super) near_field_strength: f32,
    pub(super) crossfade_ms: f32,
    pub(super) crossfade_mode_index: usize,
    pub(super) late_reverb_enabled: bool,
    pub(super) late_reverb_mix: f32,
    pub(super) late_reverb_rt60: f32,
    pub(super) late_reverb_damping: f32,
    pub(super) cached_parameters: Vec<Parameter>,
    pub(super) reflection_scene: Arc<ReflectionScene>,
}

#[derive(Clone)]
pub(super) struct BinauralFft {
    pub(super) hrtf_r2c: Arc<dyn RealToComplex<f32>>,
    pub(super) hrtf_c2r: Arc<dyn ComplexToReal<f32>>,
    pub(super) fft_r2c: Arc<dyn RealToComplex<f32>>,
    pub(super) fft_c2r: Arc<dyn ComplexToReal<f32>>,
}

pub(super) struct BinauralAnalysis {
    pub(super) temp_freq_buffer: Vec<Complex<f32>>,
    pub(super) temp_fft_scratch: Vec<Complex<f32>>,
    pub(super) sum_left: Vec<Complex<f32>>,
    pub(super) sum_right: Vec<Complex<f32>>,
    pub(super) lfe_freq: Vec<Complex<f32>>,
    pub(super) ifft_output_buf: Vec<f32>,
}

pub(super) struct BinauralCoefficients {
    pub(super) lfe_lowpass_filter: Vec<Complex<f32>>,
    pub(super) lfe_gain: f32,
    pub(super) lfe_channels: Vec<usize>,
    pub(super) main_channels: Vec<usize>,
}

pub(super) struct BinauralInput {
    pub(super) input_buffer: Vec<f32>,
    pub(super) input_fill: usize,
    pub(super) read_pos: usize,
    pub(super) write_pos: usize,
}

impl BinauralInput {
    #[inline]
    pub(super) fn copy_hop(
        &self,
        channel: usize,
        fft_size: usize,
        hop_size: usize,
        output: &mut [f32],
    ) {
        let channel_offset = channel * fft_size;
        let mask = fft_size - 1;
        for (i, sample) in output.iter_mut().take(hop_size).enumerate() {
            *sample = self.input_buffer[channel_offset + ((self.read_pos + i) & mask)];
        }
    }
}

pub(super) struct BinauralOutput {
    pub(super) output_accumulator: Vec<f32>,
    pub(super) output_accumulator_mask: usize,
    pub(super) output_accumulator_fill: usize,
    pub(super) next_add_position: usize,
    pub(super) output_read_position: usize,
    /// Number of startup samples already emitted as latency padding.
    ///
    /// The renderer needs a complete FFT frame before it can produce the
    /// first valid output.  Keep this gate in the host-facing process path so
    /// large callbacks cannot drain a frame using samples from the same
    /// callback before the reported fixed latency has elapsed.
    pub(super) latency_filled: usize,
    pub(super) output_scale: f32,
    // Output extent of already synthesized spectral frames, measured from
    // the accepted-source clock. Retain it across a later mode switch.
    pub(super) spectral_tail_remaining: usize,
}

pub(super) struct BinauralRoom {
    pub(super) reflection_delay_line: Vec<f32>,
    pub(super) reflection_write_pos: usize,
    pub(super) reflection_read_pos: usize,
    pub(super) reflection_delay_mask: usize,
    pub(super) cached_reflections: Vec<Vec<Reflection>>,
    /// Delay-sorted, same-delay/channel-merged rendering taps. Built off the
    /// audio thread so each output sample computes one delay position per
    /// group instead of one pseudo-random position per reflection.
    pub(super) reflection_groups: Vec<ReflectionDelayGroup>,
    pub(super) reflection_base_gains: Vec<[f32; 2]>,
    pub(super) reflection_gain_frames: Vec<Vec<[f32; 2]>>,
    pub(super) reflection_effective: Vec<[f32; 2]>,
    pub(super) reflection_candidate: Vec<[f32; 2]>,
    pub(super) reflection_gain_write: usize,
    pub(super) reflection_gain_read: usize,
    pub(super) reflection_gain_phase: usize,
    pub(super) fdn: math_audio_dsp::fdn::Fdn,
}

pub(super) struct ReflectionDelayGroup {
    pub(super) delay_samples: usize,
    pub(super) taps: Vec<ReflectionChannelTap>,
}

pub(super) struct ReflectionChannelTap {
    pub(super) channel: usize,
    pub(super) left_gain: f32,
    pub(super) right_gain: f32,
}

pub(super) struct BinauralCrossfade {
    pub(super) current_state_snapshot: Arc<BinauralState>,
    pub(super) crossfade_prev_state: Option<Arc<BinauralState>>,
    pub(super) crossfade_remaining: usize,
    pub(super) crossfade_total: usize,
    // Effective old transfer includes diffuse-field EQ. Double buffering keeps
    // retirement backpressure from changing the currently audible transfer.
    pub(super) effective_previous: Vec<Vec<Complex<f32>>>,
    pub(super) candidate_previous: Vec<Vec<Complex<f32>>>,
    pub(super) effective_previous_active: bool,
    pub(super) crossfade_sum_left: Vec<Complex<f32>>,
    pub(super) crossfade_sum_right: Vec<Complex<f32>>,
    pub(super) rtpghi_left: Option<RtpghiProcessor>,
    pub(super) rtpghi_right: Option<RtpghiProcessor>,
    pub(super) crossfade_mag_left: Vec<f32>,
    pub(super) crossfade_mag_right: Vec<f32>,
    pub(super) crossfade_phase_left: Vec<f32>,
    pub(super) crossfade_phase_right: Vec<f32>,
}

pub(super) struct BinauralSmoothing {
    pub(super) externalization: Smoother,
    pub(super) head_yaw_deg: AngularSmoother,
    pub(super) head_pitch_deg: AngularSmoother,
    pub(super) head_roll_deg: AngularSmoother,
    pub(super) last_hrtf_yaw: f32,
    pub(super) last_hrtf_pitch: f32,
    pub(super) last_hrtf_roll: f32,
}

pub(super) struct BinauralRetirement {
    pub(super) tx: Option<SyncSender<Arc<BinauralState>>>,
    pub(super) thread: Option<JoinHandle<()>>,
}

struct BinauralDrain {
    silence: Vec<f32>,
    has_input: bool,
    /// None before EOS; Some(0) after completion. The budget is frozen at EOS.
    remaining: Option<usize>,
}

/// Cached metadata for the decoder’s accepted HRTF resource.
///
/// Published after successful resource preparation. Reading this snapshot
/// clones an Arc without allocating or reading files on the audio thread.
#[derive(Debug, Clone, Default)]
pub struct BinauralDecoderData {
    /// Whether the decoder has completed initialization.
    pub initialized: bool,
    /// Accepted SOFA path; None when using the built-in response.
    pub loaded_sofa_path: Option<PathBuf>,
    /// Prepared impulse-response length after resampling and delay handling.
    pub ir_length: usize,
    /// Processing sample rate of the prepared response.
    pub sample_rate: f64,
}

pub struct BinauralDecoderPlugin {
    resource_data: Arc<BinauralDecoderData>,
    drain: BinauralDrain,
    /// Common causal offset applied to the currently active SOFA response.
    sofa_delay_rebase_seconds: Option<f64>,
    pub(super) state: Arc<HrtfState>,
    pub(super) config: BinauralConfig,
    pub(super) fft: BinauralFft,
    pub(super) analysis: BinauralAnalysis,
    pub(super) coefficients: BinauralCoefficients,
    pub(super) input: BinauralInput,
    pub(super) output: BinauralOutput,
    pub(super) room: BinauralRoom,
    pub(super) crossfade: BinauralCrossfade,
    pub(super) smoothing: BinauralSmoothing,
    pub(super) retirement: BinauralRetirement,
    /// Channel used to request head-angle HRTF recomputations from the
    /// background thread. Capacity one; entries wake the worker, which reads
    /// the latest pose from the atomic mailbox instead of the queued tuple.
    pub(super) hrtf_update_tx: Option<SyncSender<(f32, f32, f32)>>,
    pub(super) head_requests: Arc<HeadRequests>,
    /// Background HRTF update thread handle.
    pub(super) hrtf_update_thread: Option<JoinHandle<()>>,
    /// Lock-free count of realtime FFT failures degraded to silence.
    /// Incremented with a relaxed atomic; never logged on the audio thread.
    pub(super) fft_error_count: AtomicU64,
}

impl BinauralDecoderPlugin {
    fn publish_resource_data(&mut self, initialized: bool) {
        let state = self.state.load_full();
        self.resource_data = Arc::new(BinauralDecoderData {
            initialized,
            loaded_sofa_path: state
                ._hrtf_data
                .as_ref()
                .and_then(|_| self.config.hrtf_path.clone()),
            ir_length: state._hrtf_data.as_ref().map_or(0, |sofa| sofa.ir_length),
            sample_rate: self.config.sample_rate,
        });
    }

    pub(super) fn validate_hrtf_design_ir(&self, ir_length: usize) -> PluginResult<()> {
        let capacity = self.config.fft_size;
        if ir_length > capacity {
            return Err(format!(
                "SOFA IR length {ir_length} exceeds HRTF design capacity {capacity}; increase fft_size"
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        input_channels: usize,
        fft_size: usize,
        hrtf_path: Option<PathBuf>,
        externalization: f32,
        near_field_strength: f32,
        diffuse_field_eq: bool,
        lfe_crossover: f32,
        lfe_distance: f32,
        lfe_level: f32,
        room_model: RoomModel,
    ) -> Self {
        // Quarter-frame source hops require at least four design samples.
        assert!(
            fft_size >= 4 && fft_size.is_power_of_two() && fft_size.checked_mul(2).is_some(),
            "{}",
            BinauralError::InvalidFftSize(fft_size)
        );

        let hop_size = fft_size / 4;
        let sr = 44_100.0;
        // N remains the HRTF design grid, source-ring size and host latency.
        // A complete N-sample design FIR needs padding beyond its N/4 input hop.
        let convolution_size = fft_size
            .checked_mul(2)
            .expect("convolution FFT size overflow");
        let freq_size = convolution_size / 2 + 1;
        let mut planner = RealFftPlanner::<f32>::new();
        let hrtf_r2c = planner.plan_fft_forward(fft_size);
        let hrtf_c2r = planner.plan_fft_inverse(fft_size);
        let fft_r2c = planner.plan_fft_forward(convolution_size);
        let fft_c2r = planner.plan_fft_inverse(convolution_size);
        let scratch_len = fft_r2c.get_scratch_len().max(fft_c2r.get_scratch_len());

        let speaker_config = get_speaker_config_by_channels(input_channels)
            .unwrap_or_else(|| get_speaker_config_by_channels(2).unwrap());

        let mut lfe_channels = Vec::new();
        let mut main_channels = Vec::new();
        for s in speaker_config.speakers {
            if s.channel < input_channels {
                if s.is_lfe {
                    lfe_channels.push(s.channel);
                } else {
                    main_channels.push(s.channel);
                }
            }
        }

        let output_scale = 1.0 / convolution_size as f32;

        let mut hrtf_filters_freq =
            vec![vec![Complex::new(0.0, 0.0); freq_size * 2]; input_channels];
        for &ch in &main_channels {
            if ch == 0 {
                hrtf_filters_freq[ch][0..freq_size].fill(Complex::new(1.0, 0.0));
            } else if ch == 1 {
                hrtf_filters_freq[ch][freq_size..].fill(Complex::new(1.0, 0.0));
            } else {
                hrtf_filters_freq[ch][0..freq_size].fill(Complex::new(0.707, 0.0));
                hrtf_filters_freq[ch][freq_size..].fill(Complex::new(0.707, 0.0));
            }
        }

        // Normalize default gains to prevent clipping
        super::hrtf::normalize_hrtf_gains(
            &mut hrtf_filters_freq,
            &lfe_channels,
            freq_size,
            input_channels,
        );

        const MIN_REFLECTION_DELAY_SAMPLES: usize = 16384;
        let delay_size = fft_size
            .checked_add(hop_size)
            .and_then(|lead| lead.checked_add(MIN_REFLECTION_DELAY_SAMPLES))
            .and_then(usize::checked_next_power_of_two)
            .expect("reflection delay line size overflow");

        let initial_state = Arc::new(BinauralState {
            hrtf_filters_freq,
            design_diffuse_field_eq: None,
            reflection_gains: None,
            _hrtf_data: None,
        });

        // Bounded, allocation-free handoff for destroying replaced HRTF states
        // away from the realtime callback. If the queue is temporarily full,
        // the callback retains the state and retries on the next FFT hop.
        let (retire_tx, retire_rx) = sync_channel::<Arc<BinauralState>>(8);
        let retire_thread = std::thread::spawn(move || {
            while let Ok(state) = retire_rx.recv() {
                drop(state);
            }
        });

        let mut p = Self {
            resource_data: Arc::new(BinauralDecoderData::default()),
            drain: BinauralDrain {
                silence: vec![0.0; hop_size * input_channels],
                has_input: false,
                remaining: None,
            },
            sofa_delay_rebase_seconds: None,
            state: HrtfState::new(initial_state.clone()),
            config: BinauralConfig {
                input_channels,
                fft_size,
                hop_size,
                sample_rate: sr,
                hrtf_path,
                speaker_config,
                freq_size,
                srir_file: None,
                room_model,
                hrtf_database_dir: String::new(),
                head_width_cm: 15.0,
                ear_height_cm: 10.0,
                diffuse_field_eq,
                lfe_crossover,
                lfe_distance,
                lfe_level,
                near_field_strength,
                crossfade_ms: 50.0,
                crossfade_mode_index: 0,
                late_reverb_enabled: false,
                late_reverb_mix: 0.3,
                late_reverb_rt60: 1.0,
                late_reverb_damping: 0.3,
                cached_parameters: Vec::new(),
                reflection_scene: Arc::new(ReflectionScene::default()),
            },
            fft: BinauralFft {
                hrtf_r2c,
                hrtf_c2r,
                fft_r2c,
                fft_c2r,
            },
            analysis: BinauralAnalysis {
                temp_freq_buffer: vec![Complex::new(0.0, 0.0); freq_size],
                temp_fft_scratch: vec![Complex::new(0.0, 0.0); scratch_len],
                sum_left: vec![Complex::new(0.0, 0.0); freq_size],
                sum_right: vec![Complex::new(0.0, 0.0); freq_size],
                lfe_freq: vec![Complex::new(0.0, 0.0); freq_size],
                ifft_output_buf: vec![0.0; convolution_size],
            },
            coefficients: BinauralCoefficients {
                lfe_lowpass_filter: vec![Complex::new(1.0, 0.0); freq_size],
                lfe_gain: 1.0,
                lfe_channels,
                main_channels,
            },
            input: BinauralInput {
                input_buffer: vec![0.0; fft_size * input_channels],
                input_fill: 0,
                read_pos: 0,
                write_pos: 0,
            },
            output: BinauralOutput {
                output_accumulator: vec![0.0; fft_size * 4 * 2],
                output_accumulator_mask: (fft_size * 4) - 1,
                output_accumulator_fill: 0,
                next_add_position: 0,
                output_read_position: 0,
                latency_filled: 0,
                output_scale,
                spectral_tail_remaining: 0,
            },
            room: BinauralRoom {
                reflection_delay_line: vec![0.0; delay_size * input_channels],
                reflection_write_pos: 0,
                reflection_read_pos: 0,
                reflection_delay_mask: delay_size - 1,
                cached_reflections: vec![Vec::new(); input_channels],
                reflection_groups: Vec::new(),
                reflection_base_gains: Vec::new(),
                reflection_gain_frames: vec![Vec::new(); GAIN_HOPS],
                reflection_effective: Vec::new(),
                reflection_candidate: Vec::new(),
                reflection_gain_write: 0,
                reflection_gain_read: 0,
                reflection_gain_phase: 0,
                fdn: math_audio_dsp::fdn::Fdn::new(8, sr),
            },
            crossfade: BinauralCrossfade {
                current_state_snapshot: initial_state,
                crossfade_prev_state: None,
                crossfade_remaining: 0,
                crossfade_total: 0,
                effective_previous: vec![
                    vec![Complex::new(0.0, 0.0); freq_size * 2];
                    input_channels
                ],
                candidate_previous: vec![
                    vec![Complex::new(0.0, 0.0); freq_size * 2];
                    input_channels
                ],
                effective_previous_active: false,
                crossfade_sum_left: vec![Complex::new(0.0, 0.0); freq_size],
                crossfade_sum_right: vec![Complex::new(0.0, 0.0); freq_size],
                rtpghi_left: None,
                rtpghi_right: None,
                crossfade_mag_left: vec![0.0; freq_size],
                crossfade_mag_right: vec![0.0; freq_size],
                crossfade_phase_left: vec![0.0; freq_size],
                crossfade_phase_right: vec![0.0; freq_size],
            },
            smoothing: BinauralSmoothing {
                externalization: Smoother::new(externalization, 50.0, sr),
                head_yaw_deg: AngularSmoother::new(0.0, 10.0, sr),
                head_pitch_deg: AngularSmoother::new(0.0, 10.0, sr),
                head_roll_deg: AngularSmoother::new(0.0, 10.0, sr),
                last_hrtf_yaw: 0.0,
                last_hrtf_pitch: 0.0,
                last_hrtf_roll: 0.0,
            },
            retirement: BinauralRetirement {
                tx: Some(retire_tx),
                thread: Some(retire_thread),
            },
            hrtf_update_tx: None,
            head_requests: HeadRequests::new(),
            hrtf_update_thread: None,
            fft_error_count: AtomicU64::new(0),
        };
        p.rebuild_cached_parameters();
        p
    }

    /// Get the f64 value of parameter at PARAMS index.
    /// Order must match `params::PARAMS` exactly.
    pub(super) fn param_value(&self, index: usize) -> Option<f64> {
        match index {
            0 => None, // sofa_file (FilePath — handled separately)
            1 => Some(self.config.input_channels as f64),
            2 => Some(f64::from(self.smoothing.externalization.target())),
            3 => Some(f64::from(self.config.near_field_strength)),
            4 => Some(self.config.crossfade_mode_index as f64),
            5 => Some(if self.config.late_reverb_enabled {
                1.0
            } else {
                0.0
            }),
            6 => Some(f64::from(self.config.late_reverb_mix)),
            7 => Some(f64::from(self.config.late_reverb_rt60)),
            8 => Some(f64::from(self.config.late_reverb_damping)),
            9 => Some(f64::from(self.config.crossfade_ms)),
            10 => Some(f64::from(self.smoothing.head_yaw_deg.target())),
            11 => Some(f64::from(self.smoothing.head_pitch_deg.target())),
            12 => Some(f64::from(self.smoothing.head_roll_deg.target())),
            13 => None,
            14 => Some(f64::from(self.config.head_width_cm)),
            15 => Some(f64::from(self.config.ear_height_cm)),
            _ => None,
        }
    }

    /// Set the f64 value of parameter at PARAMS index.
    /// Order must match `params::PARAMS` exactly.
    pub(super) fn set_param_value(&mut self, index: usize, value: f64) {
        match index {
            0 => {} // sofa_file (FilePath — handled separately)
            1 => {} // input_channels (construction-only, requires buffer rebuild)
            2 => self
                .smoothing
                .externalization
                .set_target(BN[2].clamp_f64(value) as f32),
            3 => self.config.near_field_strength = BN[3].clamp_f64(value) as f32,
            4 => self.config.crossfade_mode_index = BN[4].clamp_f64(value) as usize,
            5 => self.config.late_reverb_enabled = BN[5].clamp_f64(value) > 0.5,
            6 => self.config.late_reverb_mix = BN[6].clamp_f64(value) as f32,
            7 => self.config.late_reverb_rt60 = BN[7].clamp_f64(value) as f32,
            8 => self.config.late_reverb_damping = BN[8].clamp_f64(value) as f32,
            9 => self.config.crossfade_ms = BN[9].clamp_f64(value) as f32,
            10 => self
                .smoothing
                .head_yaw_deg
                .set_target(BN[10].clamp_f64(value) as f32),
            11 => self
                .smoothing
                .head_pitch_deg
                .set_target(BN[11].clamp_f64(value) as f32),
            12 => self
                .smoothing
                .head_roll_deg
                .set_target(BN[12].clamp_f64(value) as f32),
            13 => {} // hrtf_database_dir (FilePath — handled separately)
            14 => self.config.head_width_cm = BN[14].clamp_f64(value) as f32,
            15 => self.config.ear_height_cm = BN[15].clamp_f64(value) as f32,
            _ => {}
        }
    }

    pub(super) fn rebuild_cached_parameters(&mut self) {
        self.config.cached_parameters = param_bridge::build_parameters(BN, |i| self.param_value(i));
    }

    /// Return the causal SOFA offset applied to the active filters, in seconds.
    ///
    /// The value is absent before a SOFA response has been prepared. A returned
    /// zero means the active response needed no common causal rebase.
    pub fn sofa_delay_rebase_seconds(&self) -> Option<f64> {
        self.sofa_delay_rebase_seconds
    }

    fn default_hrtf_state(&self) -> Arc<BinauralState> {
        let mut filters = vec![
            vec![Complex::new(0.0, 0.0); self.config.freq_size * 2];
            self.config.input_channels
        ];
        for &ch in &self.coefficients.main_channels {
            if ch == 0 {
                filters[ch][..self.config.freq_size].fill(Complex::new(1.0, 0.0));
            } else if ch == 1 {
                filters[ch][self.config.freq_size..].fill(Complex::new(1.0, 0.0));
            } else {
                filters[ch][..self.config.freq_size].fill(Complex::new(0.707, 0.0));
                filters[ch][self.config.freq_size..].fill(Complex::new(0.707, 0.0));
            }
        }
        super::hrtf::normalize_hrtf_gains(
            &mut filters,
            &self.coefficients.lfe_channels,
            self.config.freq_size,
            self.config.input_channels,
        );
        Arc::new(BinauralState {
            hrtf_filters_freq: filters,
            design_diffuse_field_eq: None,
            reflection_gains: Some(Self::prepare_reflection_gains(
                &self.config,
                &self.fft,
                None,
                None,
                (
                    self.smoothing.head_yaw_deg.current(),
                    self.smoothing.head_pitch_deg.current(),
                    self.smoothing.head_roll_deg.current(),
                ),
            )),
            _hrtf_data: None,
        })
    }

    pub fn try_from_params(params: BinauralDecoderParams) -> PluginResult<Self> {
        // A quarter-frame source hop must be nonzero and the padded transform
        // must fit its size type before any allocation or FFT planning.
        if params.fft_size < 4
            || !params.fft_size.is_power_of_two()
            || params.fft_size.checked_mul(2).is_none()
        {
            return Err(BinauralError::InvalidFftSize(params.fft_size).to_string());
        }
        if !super::config::SUPPORTED_INPUT_CHANNELS.contains(&params.input_channels) {
            return Err(format!(
                "unsupported binaural input channel count {}; supported counts are {:?}",
                params.input_channels,
                super::config::SUPPORTED_INPUT_CHANNELS
            ));
        }
        if params.crossfade_mode > 1 {
            return Err("crossfade_mode must be 0 (Linear) or 1 (Spectral)".to_string());
        }
        if !params.crossfade_ms.is_finite() || !(10.0..=500.0).contains(&params.crossfade_ms) {
            return Err("crossfade_ms must be finite and in 10..=500 ms".to_string());
        }
        for (name, value, min, max) in [
            ("late_reverb_mix", params.late_reverb_mix, 0.0, 1.0),
            ("late_reverb_rt60", params.late_reverb_rt60, 0.1, 5.0),
            ("late_reverb_damping", params.late_reverb_damping, 0.0, 1.0),
        ] {
            if !value.is_finite() || !(min..=max).contains(&value) {
                return Err(format!("{name} must be finite and in {min}..={max}"));
            }
        }
        let hrtf_path = if params.hrtf_file.is_empty() {
            None
        } else {
            Some(PathBuf::from(params.hrtf_file))
        };
        let mut plugin = Self::new(
            params.input_channels,
            params.fft_size,
            hrtf_path,
            params.externalization,
            params.near_field_strength,
            params.diffuse_field_eq,
            params.lfe_crossover,
            params.lfe_distance,
            params.lfe_level,
            params.room_model,
        );
        plugin.config.hrtf_database_dir = params.hrtf_database_dir;
        plugin.config.head_width_cm = params.head_width_cm;
        plugin.config.ear_height_cm = params.ear_height_cm;
        plugin.config.crossfade_mode_index = params.crossfade_mode;
        plugin.config.crossfade_ms = params.crossfade_ms;
        plugin.config.late_reverb_enabled = params.late_reverb_enabled;
        plugin.config.late_reverb_mix = params.late_reverb_mix;
        plugin.config.late_reverb_rt60 = params.late_reverb_rt60;
        plugin.config.late_reverb_damping = params.late_reverb_damping;
        if !params.srir_file.is_empty() {
            plugin.config.srir_file = Some(PathBuf::from(params.srir_file));
        }
        plugin.rebuild_cached_parameters();
        Ok(plugin)
    }

    #[must_use]
    pub fn from_params(params: BinauralDecoderParams) -> Self {
        Self::try_from_params(params).expect("invalid BinauralDecoderParams")
    }

    fn adopt_published_state(&mut self) {
        // A finite render uses the owners audible at EOS. Worker completion
        // time must not change which filters render synthetic tail input.
        if self.drain.remaining.is_some() {
            return;
        }
        // A phase-reconstructed spectral transition is not a linear filter.
        // Finish it before coalescing the latest publication; restarting its
        // phase history mid-fade would not preserve the audible signal.
        if self.config.crossfade_mode_index == 1 && self.crossfade.crossfade_remaining > 0 {
            return;
        }
        // Do not clone a newly published Arc unless it can be adopted: the
        // worker could replace it immediately, leaving our clone the final
        // owner. Contention keeps the currently audible snapshot unchanged.
        let Ok(published) = self.state.try_lock() else {
            return;
        };
        // Hold the value lock while reading its generation, then compare to
        // the audio-owned request epoch. This closes the publish/adopt race.
        let (epoch, generation) = self.state.head_publication();
        if generation != 0 && !self.head_requests.accepts_epoch(epoch) {
            return;
        }
        if published
            .reflection_gains
            .as_ref()
            .is_some_and(|g| g.len() != self.room.reflection_base_gains.len())
        {
            return;
        }
        if Arc::ptr_eq(&published, &self.crossfade.current_state_snapshot) {
            return;
        }

        let interrupted =
            self.crossfade.crossfade_remaining > 0 && self.crossfade.crossfade_prev_state.is_some();
        if interrupted {
            let alpha = 1.0
                - self.crossfade.crossfade_remaining as f32 / self.crossfade.crossfade_total as f32;
            let Some(old) = self.crossfade.crossfade_prev_state.as_ref() else {
                return;
            };
            let current = &self.crossfade.current_state_snapshot;
            for ch in 0..self.config.input_channels {
                for ear in 0..2 {
                    for k in 0..self.config.freq_size {
                        let index = ear * self.config.freq_size + k;
                        let previous = if self.crossfade.effective_previous_active {
                            self.crossfade.effective_previous[ch][index]
                        } else {
                            old.hrtf_filters_freq[ch][index]
                        };
                        let destination = current.hrtf_filters_freq[ch][index];
                        self.crossfade.candidate_previous[ch][index] =
                            previous * (1.0 - alpha) + destination * alpha;
                    }
                }
            }
        }

        if interrupted {
            let alpha = 1.0
                - self.crossfade.crossfade_remaining as f32 / self.crossfade.crossfade_total as f32;
            let Some(old) = self.crossfade.crossfade_prev_state.as_ref() else {
                return;
            };
            let current = &self.crossfade.current_state_snapshot;
            for i in 0..self.room.reflection_base_gains.len() {
                let previous = if self.crossfade.effective_previous_active {
                    self.room.reflection_effective[i]
                } else {
                    old.reflection_gains
                        .as_ref()
                        .and_then(|g| g.get(i))
                        .copied()
                        .unwrap_or(self.room.reflection_base_gains[i])
                };
                let target = current
                    .reflection_gains
                    .as_ref()
                    .and_then(|g| g.get(i))
                    .copied()
                    .unwrap_or(self.room.reflection_base_gains[i]);
                self.room.reflection_candidate[i] =
                    std::array::from_fn(|ear| previous[ear] * (1.0 - alpha) + target[ear] * alpha);
            }
        }

        // Interrupted fades must be retired before replacing their owner.
        // Backpressure postpones adoption, preserving the current fade and
        // the latest publication until the next hop can try again.
        if let Some(previous) = self.crossfade.crossfade_prev_state.take() {
            let Some(tx) = &self.retirement.tx else {
                self.crossfade.crossfade_prev_state = Some(previous);
                return;
            };
            if let Err(TrySendError::Full(previous) | TrySendError::Disconnected(previous)) =
                tx.try_send(previous)
            {
                self.crossfade.crossfade_prev_state = Some(previous);
                return;
            }
        }

        if interrupted {
            std::mem::swap(
                &mut self.room.reflection_effective,
                &mut self.room.reflection_candidate,
            );
            std::mem::swap(
                &mut self.crossfade.effective_previous,
                &mut self.crossfade.candidate_previous,
            );
        }
        self.crossfade.effective_previous_active = interrupted;
        let previous = std::mem::replace(
            &mut self.crossfade.current_state_snapshot,
            Arc::clone(&published),
        );
        self.crossfade.crossfade_prev_state = Some(previous);
        let samples = (self.config.sample_rate as f32 * self.config.crossfade_ms * 0.001) as usize;
        let total = samples.div_ceil(self.config.hop_size) * self.config.hop_size;
        self.crossfade.crossfade_total = total;
        self.crossfade.crossfade_remaining = total;
        if self.config.crossfade_mode_index == 1 {
            if let Some(rtpghi) = &mut self.crossfade.rtpghi_left {
                rtpghi.reset();
            }
            if let Some(rtpghi) = &mut self.crossfade.rtpghi_right {
                rtpghi.reset();
            }
        }
    }

    /// Count an FFT failure and silence this hop's accumulator segment.
    /// The block degrades to silence instead of logging or panicking on the
    /// audio thread. Fixed loop over existing storage; allocates nothing.
    fn fail_audio_block(&mut self) {
        self.fft_error_count.fetch_add(1, Ordering::Relaxed);
        let n = self.fft.fft_r2c.len();
        let mask = self.output.output_accumulator_mask;
        for i in 0..n {
            let idx = ((self.output.next_add_position + i) & mask) * 2;
            self.output.output_accumulator[idx] = 0.0;
            self.output.output_accumulator[idx + 1] = 0.0;
        }
    }

    pub(super) fn process_audio_block(&mut self) {
        self.retire_completed_crossfade_state();
        // EOS renders the active filter/crossfade snapshot. A pending tracking
        // publication belongs to the next stream, after reset.
        if self.drain.remaining.is_none() {
            self.adopt_published_state();
        }
        // Keep an owner in current_state_snapshot throughout this block. A
        // concurrent publication cannot make this local clone the final owner.
        self.queue_reflection_gains();
        let new_state = Arc::clone(&self.crossfade.current_state_snapshot);

        let state = &new_state;
        let filters = &state.hrtf_filters_freq;

        let n = self.fft.fft_r2c.len();
        let freq_size = self.config.freq_size;
        let mask = self.output.output_accumulator_mask;
        let scale = self.output.output_scale;

        // Check if we need crossfade blending
        let crossfading =
            self.crossfade.crossfade_remaining > 0 && self.crossfade.crossfade_prev_state.is_some();

        if crossfading {
            // crossfading already proved the previous snapshot exists;
            // degrade to silence rather than panic if that ever breaks.
            let Some(prev) = self.crossfade.crossfade_prev_state.as_ref().map(Arc::clone) else {
                self.fail_audio_block();
                return;
            };
            let prev_filters = &prev.hrtf_filters_freq;

            self.analysis.sum_left.fill(Complex::new(0.0, 0.0));
            self.analysis.sum_right.fill(Complex::new(0.0, 0.0));
            self.analysis.lfe_freq.fill(Complex::new(0.0, 0.0));

            // We need the FFT of each channel's input. Since both old and new use the same input,
            // we compute the FFT once per channel and apply both filter sets.
            // But the FFT output is stored in temp_freq_buffer, so we need to process per-channel.

            // Old state accumulators
            self.crossfade
                .crossfade_sum_left
                .fill(Complex::new(0.0, 0.0));
            self.crossfade
                .crossfade_sum_right
                .fill(Complex::new(0.0, 0.0));

            for &ch in &self.coefficients.main_channels {
                self.analysis.ifft_output_buf.fill(0.0);
                self.input.copy_hop(
                    ch,
                    self.config.fft_size,
                    self.config.hop_size,
                    &mut self.analysis.ifft_output_buf,
                );

                if self
                    .fft
                    .fft_r2c
                    .process_with_scratch(
                        &mut self.analysis.ifft_output_buf,
                        &mut self.analysis.temp_freq_buffer,
                        &mut self.analysis.temp_fft_scratch,
                    )
                    .is_err()
                {
                    self.fail_audio_block();
                    return;
                }

                // New filters
                let hrtf_new = &filters[ch];
                complex_mul_add_simd(
                    &mut self.analysis.sum_left,
                    &self.analysis.temp_freq_buffer,
                    &hrtf_new[0..freq_size],
                );
                complex_mul_add_simd(
                    &mut self.analysis.sum_right,
                    &self.analysis.temp_freq_buffer,
                    &hrtf_new[freq_size..],
                );

                // Old filters
                let hrtf_old = if self.crossfade.effective_previous_active {
                    &self.crossfade.effective_previous[ch]
                } else {
                    &prev_filters[ch]
                };
                complex_mul_add_simd(
                    &mut self.crossfade.crossfade_sum_left,
                    &self.analysis.temp_freq_buffer,
                    &hrtf_old[0..freq_size],
                );
                complex_mul_add_simd(
                    &mut self.crossfade.crossfade_sum_right,
                    &self.analysis.temp_freq_buffer,
                    &hrtf_old[freq_size..],
                );
            }

            // Blend old and new in frequency domain using crossfade gain
            // Linear crossfade: new_gain goes from 0.0 to 1.0 over the crossfade period
            let new_gain = if self.crossfade.crossfade_total > 0 {
                1.0 - (self.crossfade.crossfade_remaining as f32
                    / self.crossfade.crossfade_total as f32)
            } else {
                1.0
            };
            let old_gain = 1.0 - new_gain;

            let use_spectral = self.config.crossfade_mode_index == 1
                && self.crossfade.rtpghi_left.is_some()
                && self.crossfade.rtpghi_right.is_some();

            if use_spectral {
                self.output.spectral_tail_remaining =
                    self.config.fft_size + n - self.config.hop_size;
                // Spectral mode: magnitude interpolation + RTPGHI phase reconstruction
                // This avoids comb-filter artifacts from complex-domain blending.
                for k in 0..freq_size {
                    let mag_new_l = (self.analysis.sum_left[k].re * self.analysis.sum_left[k].re
                        + self.analysis.sum_left[k].im * self.analysis.sum_left[k].im)
                        .sqrt();
                    let mag_old_l = (self.crossfade.crossfade_sum_left[k].re
                        * self.crossfade.crossfade_sum_left[k].re
                        + self.crossfade.crossfade_sum_left[k].im
                            * self.crossfade.crossfade_sum_left[k].im)
                        .sqrt();
                    self.crossfade.crossfade_mag_left[k] =
                        mag_old_l * old_gain + mag_new_l * new_gain;

                    let mag_new_r = (self.analysis.sum_right[k].re * self.analysis.sum_right[k].re
                        + self.analysis.sum_right[k].im * self.analysis.sum_right[k].im)
                        .sqrt();
                    let mag_old_r = (self.crossfade.crossfade_sum_right[k].re
                        * self.crossfade.crossfade_sum_right[k].re
                        + self.crossfade.crossfade_sum_right[k].im
                            * self.crossfade.crossfade_sum_right[k].im)
                        .sqrt();
                    self.crossfade.crossfade_mag_right[k] =
                        mag_old_r * old_gain + mag_new_r * new_gain;
                }

                // RTPGHI phase reconstruction from interpolated magnitudes
                // Safety: use_spectral already checked is_some() above.
                let Some(rtpghi_l) = self.crossfade.rtpghi_left.as_mut() else {
                    self.fail_audio_block();
                    return;
                };
                rtpghi_l.process_frame_into(
                    &self.crossfade.crossfade_mag_left[..freq_size],
                    &mut self.crossfade.crossfade_phase_left[..freq_size],
                );
                let Some(rtpghi_r) = self.crossfade.rtpghi_right.as_mut() else {
                    self.fail_audio_block();
                    return;
                };
                rtpghi_r.process_frame_into(
                    &self.crossfade.crossfade_mag_right[..freq_size],
                    &mut self.crossfade.crossfade_phase_right[..freq_size],
                );

                // Reconstruct complex spectrum from blended magnitude + reconstructed phase
                for k in 0..freq_size {
                    let (sin_l, cos_l) = f64::from(self.crossfade.crossfade_phase_left[k]).sin_cos();
                    self.analysis.sum_left[k] = Complex::new(
                        self.crossfade.crossfade_mag_left[k] * cos_l as f32,
                        self.crossfade.crossfade_mag_left[k] * sin_l as f32,
                    );

                    let (sin_r, cos_r) = f64::from(self.crossfade.crossfade_phase_right[k]).sin_cos();
                    self.analysis.sum_right[k] = Complex::new(
                        self.crossfade.crossfade_mag_right[k] * cos_r as f32,
                        self.crossfade.crossfade_mag_right[k] * sin_r as f32,
                    );
                }
            } else {
                // Linear mode: simple complex-domain blend (original behavior)
                for k in 0..freq_size {
                    self.analysis.sum_left[k] = self.analysis.sum_left[k] * new_gain
                        + self.crossfade.crossfade_sum_left[k] * old_gain;
                    self.analysis.sum_right[k] = self.analysis.sum_right[k] * new_gain
                        + self.crossfade.crossfade_sum_right[k] * old_gain;
                }
            }

            // Release the temporary owner before the reclaimer can destroy
            // the retained fade state. Otherwise this local Arc could become
            // the final owner and free the filters on the audio thread.
            drop(prev);

            // Advance crossfade
            self.crossfade.crossfade_remaining = self
                .crossfade
                .crossfade_remaining
                .saturating_sub(self.config.hop_size);
            if self.crossfade.crossfade_remaining == 0 {
                self.retire_completed_crossfade_state();
            }
        } else {
            // Normal path -- no crossfade
            self.analysis.sum_left.fill(Complex::new(0.0, 0.0));
            self.analysis.sum_right.fill(Complex::new(0.0, 0.0));
            self.analysis.lfe_freq.fill(Complex::new(0.0, 0.0));

            for &ch in &self.coefficients.main_channels {
                self.analysis.ifft_output_buf.fill(0.0);
                self.input.copy_hop(
                    ch,
                    self.config.fft_size,
                    self.config.hop_size,
                    &mut self.analysis.ifft_output_buf,
                );

                if self
                    .fft
                    .fft_r2c
                    .process_with_scratch(
                        &mut self.analysis.ifft_output_buf,
                        &mut self.analysis.temp_freq_buffer,
                        &mut self.analysis.temp_fft_scratch,
                    )
                    .is_err()
                {
                    self.fail_audio_block();
                    return;
                }
                let hrtf = &filters[ch];
                complex_mul_add_simd(
                    &mut self.analysis.sum_left,
                    &self.analysis.temp_freq_buffer,
                    &hrtf[0..freq_size],
                );
                complex_mul_add_simd(
                    &mut self.analysis.sum_right,
                    &self.analysis.temp_freq_buffer,
                    &hrtf[freq_size..],
                );
            }
        }

        // LFE processing (same for both paths -- LFE doesn't use HRTF filters)
        if crossfading {
            self.analysis.lfe_freq.fill(Complex::new(0.0, 0.0));
        } else {
            // lfe_freq already zeroed above in normal path
        }
        for &ch in &self.coefficients.lfe_channels {
            self.analysis.ifft_output_buf.fill(0.0);
            self.input.copy_hop(
                ch,
                self.config.fft_size,
                self.config.hop_size,
                &mut self.analysis.ifft_output_buf,
            );

            if self
                .fft
                .fft_r2c
                .process_with_scratch(
                    &mut self.analysis.ifft_output_buf,
                    &mut self.analysis.temp_freq_buffer,
                    &mut self.analysis.temp_fft_scratch,
                )
                .is_err()
            {
                self.fail_audio_block();
                return;
            }
            complex_mul_add_simd(
                &mut self.analysis.lfe_freq,
                &self.analysis.temp_freq_buffer,
                &self.coefficients.lfe_lowpass_filter,
            );
        }

        // Left IFFT
        self.analysis.sum_left[0].im = 0.0;
        self.analysis.sum_left[freq_size - 1].im = 0.0;
        if self
            .fft
            .fft_c2r
            .process_with_scratch(
                &mut self.analysis.sum_left,
                &mut self.analysis.ifft_output_buf,
                &mut self.analysis.temp_fft_scratch,
            )
            .is_err()
        {
            self.fail_audio_block();
            return;
        }
        for i in 0..n {
            let idx = (self.output.next_add_position + i) & mask;
            self.output.output_accumulator[idx * 2] += self.analysis.ifft_output_buf[i] * scale;
        }

        // Right IFFT
        self.analysis.sum_right[0].im = 0.0;
        self.analysis.sum_right[freq_size - 1].im = 0.0;
        if self
            .fft
            .fft_c2r
            .process_with_scratch(
                &mut self.analysis.sum_right,
                &mut self.analysis.ifft_output_buf,
                &mut self.analysis.temp_fft_scratch,
            )
            .is_err()
        {
            self.fail_audio_block();
            return;
        }
        for i in 0..n {
            let idx = (self.output.next_add_position + i) & mask;
            self.output.output_accumulator[idx * 2 + 1] += self.analysis.ifft_output_buf[i] * scale;
        }

        // LFE IFFT
        if !self.coefficients.lfe_channels.is_empty() {
            self.analysis.lfe_freq[0].im = 0.0;
            self.analysis.lfe_freq[freq_size - 1].im = 0.0;
            if self
                .fft
                .fft_c2r
                .process_with_scratch(
                    &mut self.analysis.lfe_freq,
                    &mut self.analysis.ifft_output_buf,
                    &mut self.analysis.temp_fft_scratch,
                )
                .is_err()
            {
                self.fail_audio_block();
                return;
            }
            let lfe_g = scale * self.coefficients.lfe_gain;
            for i in 0..n {
                let idx = (self.output.next_add_position + i) & mask;
                let s = self.analysis.ifft_output_buf[i] * lfe_g;
                self.output.output_accumulator[idx * 2] += s;
                self.output.output_accumulator[idx * 2 + 1] += s;
            }
        }

        self.output.next_add_position =
            (self.output.next_add_position + self.config.hop_size) & mask;
        self.output.output_accumulator_fill += self.config.hop_size;
    }

    pub(super) fn apply_reflections(&mut self, output: &mut [f32], nf: usize) {
        let ext = self.smoothing.externalization.current();
        let delay_mask = self.room.reflection_delay_mask;

        for i in 0..nf {
            if ext > 0.01 {
                let mut rl = 0.0;
                let mut rr = 0.0;
                let mut gain_index = 0;
                for group in &self.room.reflection_groups {
                    let r_pos = (self.room.reflection_read_pos + delay_mask + 1
                        - group.delay_samples)
                        & delay_mask;
                    let delayed_frame = &self.room.reflection_delay_line[r_pos
                        * self.config.input_channels
                        ..(r_pos + 1) * self.config.input_channels];
                    for tap in &group.taps {
                        let source = delayed_frame[tap.channel] * ext;
                        let gain = self.room.reflection_gain_frames[self.room.reflection_gain_read]
                            .get(gain_index)
                            .copied()
                            .unwrap_or([tap.left_gain, tap.right_gain]);
                        rl += source * gain[0];
                        rr += source * gain[1];
                        gain_index += 1;
                    }
                }
                output[i * 2] += rl;
                output[i * 2 + 1] += rr;
            }
            self.room.reflection_read_pos = (self.room.reflection_read_pos + 1) & delay_mask;
            self.room.reflection_gain_phase += 1;
            if self.room.reflection_gain_phase == self.config.hop_size {
                self.room.reflection_gain_phase = 0;
                self.room.reflection_gain_read =
                    (self.room.reflection_gain_read + 1) & (GAIN_HOPS - 1);
            }
        }
    }

    pub(super) fn max_reflection_delay_samples(&self) -> usize {
        let delay_size = self.room.reflection_delay_mask + 1;
        delay_size.saturating_sub(self.config.fft_size + self.config.hop_size)
    }

    pub(super) fn rebuild_reflection_groups(&mut self) {
        self.shutdown_hrtf_update_thread();
        use std::collections::BTreeMap;

        let max_delay = self.max_reflection_delay_samples();
        let mut merged = BTreeMap::<(usize, usize), (f32, f32)>::new();
        for (channel, reflections) in self.room.cached_reflections.iter().enumerate() {
            for reflection in reflections {
                let delay_samples = reflection.delay_samples.min(max_delay);
                let (left, right) = reflection
                    .hrtf_filter
                    .as_ref()
                    .map_or((reflection.left_gain, reflection.right_gain), |hrtf| {
                        (hrtf.left_gain_broadband, hrtf.right_gain_broadband)
                    });
                let gains = merged
                    .entry((delay_samples, channel))
                    .or_insert((0.0, 0.0));
                gains.0 += reflection.gain * left;
                gains.1 += reflection.gain * right;
            }
        }

        self.room.reflection_groups.clear();
        for ((delay_samples, channel), (left_gain, right_gain)) in merged {
            let needs_group = self
                .room
                .reflection_groups
                .last()
                .is_none_or(|group| group.delay_samples != delay_samples);
            if needs_group {
                self.room.reflection_groups.push(ReflectionDelayGroup {
                    delay_samples,
                    taps: Vec::new(),
                });
            }
            self.room
                .reflection_groups
                .last_mut()
                .expect("reflection group was just created")
                .taps
                .push(ReflectionChannelTap {
                    channel,
                    left_gain,
                    right_gain,
                });
        }
        self.configure_reflection_tracking();
    }

    fn linearize_filters(
        filters: Vec<Vec<Complex<f32>>>,
        eq: Option<&[Vec<Complex<f32>>; 2]>,
        fft: &BinauralFft,
    ) -> Vec<Vec<Complex<f32>>> {
        let bins = fft.hrtf_r2c.len() / 2 + 1;
        filters
            .into_iter()
            .map(|filter| {
                let mut result = Vec::with_capacity(2 * (fft.fft_r2c.len() / 2 + 1));
                for ear in 0..2 {
                    let mut design = filter[ear * bins..(ear + 1) * bins].to_vec();
                    if let Some(eq) = eq {
                        for (h, e) in design.iter_mut().zip(&eq[ear]) {
                            *h *= *e;
                        }
                    }
                    result.extend(super::filter::linear_convolution_spectrum(
                        design,
                        &fft.hrtf_c2r,
                        &fft.fft_r2c,
                    ));
                }
                result
            })
            .collect()
    }

    fn source_for_current_head(
        &self,
        azimuth: f32,
        elevation: f32,
    ) -> sotf_host::sofa::SourcePosition {
        let (azimuth, elevation) = Self::rotate_speaker_position(
            azimuth,
            elevation,
            self.smoothing.head_yaw_deg.current(),
            self.smoothing.head_pitch_deg.current(),
            self.smoothing.head_roll_deg.current(),
        );
        sotf_host::sofa::SourcePosition::new(azimuth, elevation, 1.0)
    }

    /// Apply the inverse of the head rotation to a speaker's (azimuth, elevation) pair.
    ///
    /// Head rotation convention:
    ///   - Yaw (Z axis): positive = head turned left
    ///   - Pitch (Y axis): positive = head tilted up
    ///   - Roll (X axis): positive = head tilted right
    ///
    /// To make virtual sources appear world-locked (they stay fixed while the head moves),
    /// we apply the *inverse* head rotation to the speaker positions before VBAP lookup.
    /// The inverse projects world directions into the forward/left/up head basis.
    pub(super) fn rotate_speaker_position(
        azimuth: f32,
        elevation: f32,
        yaw: f32,
        pitch: f32,
        roll: f32,
    ) -> (f32, f32) {
        if yaw == 0.0 && pitch == 0.0 && roll == 0.0 {
            return (azimuth, elevation);
        }

        // Convert spherical -> Cartesian unit vector
        // Coordinate system matches SourcePosition::to_cartesian_unit_vector:
        //   x = cos(el)*cos(az), y = cos(el)*sin(az), z = sin(el)
        let az = azimuth.to_radians();
        let el = elevation.to_radians();
        let x = el.cos() * az.cos();
        let y = el.cos() * az.sin();
        let z = el.sin();

        // Apply inverse head rotation (transpose = inverse for orthogonal matrices).
        // With x forward, y left, z up, positive pitch-up is Ry(-pitch).
        // Forward order is Rz(yaw) * Ry(-pitch) * Rx(roll); the inverse is
        // Rx(-roll) * Ry(pitch) * Rz(-yaw).

        let yaw_r = yaw.to_radians();
        let pitch_r = pitch.to_radians();
        let roll_r = roll.to_radians();

        let (sy, cy) = yaw_r.sin_cos();
        let (sp, cp) = pitch_r.sin_cos();
        let (sr, cr) = roll_r.sin_cos();

        // Rz(-yaw): rotate around Z by -yaw
        let x1 = cy * x + sy * y;
        let y1 = -sy * x + cy * y;
        let z1 = z;

        // Ry(pitch): inverse of the positive pitch-up head rotation
        let x2 = cp * x1 + sp * z1;
        let y2 = y1;
        let z2 = -sp * x1 + cp * z1;

        // Rx(-roll): rotate around X by -roll
        let x3 = x2;
        let y3 = cr * y2 + sr * z2;
        let z3 = -sr * y2 + cr * z2;

        // Convert back to spherical coordinates
        let new_az = y3.atan2(x3).to_degrees();
        let horiz = (x3 * x3 + y3 * y3).sqrt();
        let new_el = z3.atan2(horiz).to_degrees();

        (new_az, new_el)
    }

    /// Recompute HRTF filters with head-angle-rotated speaker positions and push a new state.
    ///
    /// Spawn (or restart) the background HRTF update thread.
    ///
    /// The thread listens for head-angle triples and recomputes the HRTF state
    /// off the audio thread. Native HRTFs and fallback reflection scenes both
    /// use the immutable worker epoch.
    pub(super) fn spawn_hrtf_update_thread(&mut self) {
        self.shutdown_hrtf_update_thread();

        // Native HRTFs and fallback reflection panning both need head updates.
        // The dry fallback matrix stays unchanged when no SOFA is loaded.
        if self.state.load()._hrtf_data.is_none() && self.config.reflection_scene.rays.is_empty() {
            return;
        }

        let state = Arc::clone(&self.state);
        // The worker owns a stable dataset/configuration for its entire epoch.
        // A replacement cannot mix old spectra with new measurement indices.
        let base = state.load();
        let config = self.config.clone();
        let fft = self.fft.clone();
        let lfe_channels = self.coefficients.lfe_channels.clone();
        let prepared = base._hrtf_data.as_ref().map(|sofa| {
            super::hrtf::prepare_hrtf_spectra(
                sofa,
                config.fft_size,
                config.sample_rate,
                &fft.hrtf_r2c,
            )
        });
        self.head_requests.start();
        let requests = Arc::clone(&self.head_requests);
        let (tx, rx) = sync_channel(1);
        let handle = std::thread::spawn(move || {
            run_head_worker(rx, requests, state, move |pose| {
                Ok(Self::compute_head_rotated_hrtf_state(
                    &base,
                    &config,
                    prepared.as_ref(),
                    &fft,
                    &lfe_channels,
                    pose.angles,
                ))
            });
        });

        self.hrtf_update_tx = Some(tx);
        self.hrtf_update_thread = Some(handle);
    }

    pub(super) fn shutdown_hrtf_update_thread(&mut self) {
        self.head_requests.stop();
        // Dropping the sender unblocks the receiver's recv() with an error,
        // causing the thread to exit cleanly.
        self.hrtf_update_tx.take();
        if let Some(handle) = self.hrtf_update_thread.take()
            && let Err(e) = handle.join()
        {
            log::warn!("[BinauralDecoder] HRTF update thread panicked: {e:?}");
        }
    }

    /// Recompute a new `BinauralState` for the given head angles.
    /// This is the CPU-heavy work that now runs off the audio thread.
    pub(super) fn compute_head_rotated_hrtf_state(
        state: &Arc<BinauralState>,
        config: &BinauralConfig,
        prepared: Option<&super::hrtf::PreparedHrtfSpectra>,
        fft: &BinauralFft,
        lfe_channels: &[usize],
        angles: (f32, f32, f32),
    ) -> Arc<BinauralState> {
        let (yaw, pitch, roll) = angles;
        if config.sample_rate == 0.0 {
            return Arc::clone(state);
        }

        let state_guard = state;
        let Some(sofa_ref) = state_guard._hrtf_data.as_deref() else {
            return Arc::new(BinauralState {
                hrtf_filters_freq: state.hrtf_filters_freq.clone(),
                design_diffuse_field_eq: state.design_diffuse_field_eq.clone(),
                reflection_gains: Some(Self::prepare_reflection_gains(
                    config, fft, None, None, angles,
                )),
                _hrtf_data: None,
            });
        };
        let prepared = prepared.expect("SOFA worker owns prepared spectra");
        let design_bins = config.fft_size / 2 + 1;
        let mut filters =
            vec![vec![Complex::new(0.0, 0.0); design_bins * 2]; config.input_channels];

        for spk in config.speaker_config.speakers {
            let ch = spk.channel;
            if ch >= config.input_channels || lfe_channels.contains(&ch) {
                continue;
            }
            let (rotated_az, rotated_el) =
                Self::rotate_speaker_position(spk.azimuth, spk.elevation, yaw, pitch, roll);
            let tgt = sotf_host::sofa::SourcePosition::new(rotated_az, rotated_el, 1.0);
            let (near, gains) = super::hrtf::find_hrtf_neighbors(sofa_ref, &tgt);
            let (l_fft, r_fft) = super::hrtf::interpolate_hrtf_prepared(
                &near,
                &gains,
                prepared,
                config.fft_size,
                config.sample_rate,
                config.near_field_strength,
                tgt.azimuth,
                tgt.elevation,
            );
            filters[ch][..design_bins].copy_from_slice(&l_fft[..design_bins]);
            filters[ch][design_bins..].copy_from_slice(&r_fft[..design_bins]);
        }

        super::hrtf::normalize_hrtf_gains(
            &mut filters,
            lfe_channels,
            design_bins,
            config.input_channels,
        );

        // Diffuse-field EQ depends on the dataset, not on head orientation.
        // Reuse the load-time result instead of transforming every SOFA
        // measurement again for each tracking update.
        let eq = state_guard.design_diffuse_field_eq.clone();

        let filters = Self::linearize_filters(filters, eq.as_ref(), fft);
        let sofa_clone = state_guard._hrtf_data.clone();

        Arc::new(BinauralState {
            hrtf_filters_freq: filters,
            design_diffuse_field_eq: eq,
            reflection_gains: Some(Self::prepare_reflection_gains(
                config,
                fft,
                Some(sofa_ref),
                Some(prepared),
                angles,
            )),
            _hrtf_data: sofa_clone,
        })
    }

    pub(super) fn reset_state(&mut self) {
        if self.head_requests.invalidate() {
            self.smoothing.last_hrtf_yaw = f32::INFINITY;
            self.smoothing.last_hrtf_pitch = f32::INFINITY;
            self.smoothing.last_hrtf_roll = f32::INFINITY;
        }
        self.drain.has_input = false;
        self.drain.remaining = None;
        self.input.input_fill = 0;
        self.input.read_pos = 0;
        self.input.write_pos = 0;
        self.input.input_buffer.fill(0.0);
        self.output.output_accumulator.fill(0.0);
        self.output.output_accumulator_fill = 0;
        self.output.next_add_position = 0;
        self.output.output_read_position = 0;
        self.output.latency_filled = 0;
        self.output.spectral_tail_remaining = 0;
        self.room.reflection_delay_line.fill(0.0);
        self.room.reflection_write_pos = 0;
        self.room.reflection_read_pos = 0;
        self.reset_reflection_tracking();
        // Clear crossfade state on reset
        self.crossfade.crossfade_remaining = 0;
        self.crossfade.effective_previous_active = false;
        self.retire_completed_crossfade_state();
        // Reset RTPGHI state so stale phase history is not carried across resets
        if let Some(ref mut rtpghi) = self.crossfade.rtpghi_left {
            rtpghi.reset();
        }
        if let Some(ref mut rtpghi) = self.crossfade.rtpghi_right {
            rtpghi.reset();
        }
        self.room.fdn.reset();
    }

    pub(super) fn retire_completed_crossfade_state(&mut self) {
        if self.crossfade.crossfade_remaining != 0 {
            return;
        }
        let Some(old_state) = self.crossfade.crossfade_prev_state.take() else {
            return;
        };
        let Some(tx) = &self.retirement.tx else {
            self.crossfade.crossfade_prev_state = Some(old_state);
            return;
        };
        match tx.try_send(old_state) {
            Ok(()) => {}
            Err(TrySendError::Full(old_state) | TrySendError::Disconnected(old_state)) => {
                self.crossfade.crossfade_prev_state = Some(old_state);
            }
        }
    }
}

impl Drop for BinauralDecoderPlugin {
    fn drop(&mut self) {
        self.shutdown_hrtf_update_thread();
        self.retirement.tx.take();
        if let Some(handle) = self.retirement.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Plugin for BinauralDecoderPlugin {
    fn info(&self) -> PluginInfo {
        PluginInfo::new("Binaural Decoder", env!("CARGO_PKG_VERSION"), "SotF")
    }
    fn input_channels(&self) -> usize {
        self.config.input_channels
    }
    fn output_channels(&self) -> usize {
        2
    }
    fn compile_metadata(&self) -> PluginCompileMetadata {
        PluginCompileMetadata::boundary(PluginCostClass::Convolution, self.latency_samples())
    }
    fn parameters(&self) -> Vec<Parameter> {
        self.config.cached_parameters.clone()
    }
    fn set_parameter(&mut self, id: ParameterId, val: ParameterValue) -> PluginResult<()> {
        if self.drain.remaining.is_some() {
            return Err("BinauralDecoder: reset before changing parameters after drain".into());
        }
        // Parameters not in PARAMS — handle separately
        if id.as_str() == "crossfade_ms" {
            let v = val
                .as_float()
                .ok_or_else(|| "crossfade_ms must be a float".to_string())?;
            if v.is_finite() && (10.0..=500.0).contains(&v) {
                self.config.crossfade_ms = v;
            }
            self.rebuild_cached_parameters();
            return Ok(());
        }
        if id.as_str() == "sofa_file" || id.as_str() == "hrtf_file" {
            let path_str = val
                .as_string()
                .ok_or_else(|| format!("{} must be a string", id.as_str()))?
                .to_string();
            let new_path = if path_str.is_empty() {
                None
            } else {
                Some(PathBuf::from(&path_str))
            };
            if let Some(ref p) = new_path
                && self.config.sample_rate > 0.0
            {
                let loaded = load_sofa(p)
                    .map_err(|e| format!("Failed to load HRTF file '{path_str}': {e}"))?;
                let delay_rebase_seconds = loaded.delay_rebase_seconds;
                let mut sofa = loaded.data;

                if sofa.sample_rate != self.config.sample_rate {
                    super::hrtf::resample_sofa(&mut sofa, self.config.sample_rate)
                        .map_err(|e| format!("HRTF resample failed: {e}"))?;
                }
                self.validate_hrtf_design_ir(sofa.ir_length)?;
                super::hrtf::validate_prepared_hrtf_storage(
                    sofa.num_measurements,
                    self.config.fft_size,
                )?;

                let design_bins = self.config.fft_size / 2 + 1;
                let mut filters =
                    vec![vec![Complex::new(0.0, 0.0); design_bins * 2]; self.config.input_channels];
                for spk in self.config.speaker_config.speakers {
                    let ch = spk.channel;
                    if ch >= self.config.input_channels
                        || self.coefficients.lfe_channels.contains(&ch)
                    {
                        continue;
                    }
                    let tgt = self.source_for_current_head(spk.azimuth, spk.elevation);
                    let (near, gains) = super::hrtf::find_hrtf_neighbors(&sofa, &tgt);
                    let (l_fft, r_fft) = super::hrtf::interpolate_hrtf_frequency_domain(
                        &near,
                        &gains,
                        &sofa,
                        self.config.fft_size,
                        self.config.sample_rate,
                        &self.fft.hrtf_r2c,
                        self.config.near_field_strength,
                        tgt.azimuth,
                        tgt.elevation,
                    );
                    filters[ch][..design_bins].copy_from_slice(&l_fft[..design_bins]);
                    filters[ch][design_bins..].copy_from_slice(&r_fft[..design_bins]);
                }
                super::hrtf::normalize_hrtf_gains(
                    &mut filters,
                    &self.coefficients.lfe_channels,
                    design_bins,
                    self.config.input_channels,
                );
                let eq = if self.config.diffuse_field_eq {
                    Some(
                        super::filter::compute_diffuse_field_eq(
                            &sofa,
                            self.config.fft_size,
                            self.config.sample_rate,
                            &self.fft.hrtf_r2c,
                        )
                        .map_err(|e| format!("Diffuse field EQ calculation failed: {e}"))?,
                    )
                } else {
                    None
                };
                let filters = Self::linearize_filters(filters, eq.as_ref(), &self.fft);
                let new_state = Arc::new(BinauralState {
                    hrtf_filters_freq: filters,
                    design_diffuse_field_eq: eq,
                    reflection_gains: Some(Self::prepare_reflection_gains(
                        &self.config,
                        &self.fft,
                        Some(&sofa),
                        None,
                        (
                            self.smoothing.head_yaw_deg.current(),
                            self.smoothing.head_pitch_deg.current(),
                            self.smoothing.head_roll_deg.current(),
                        ),
                    )),
                    _hrtf_data: Some(Arc::new(sofa)),
                });
                // Commit only after every fallible load/resample/filter step
                // succeeds. The old worker and state remain valid on error.
                self.shutdown_hrtf_update_thread();
                self.config.hrtf_path = new_path;
                self.state.store(new_state);
                self.sofa_delay_rebase_seconds = Some(delay_rebase_seconds);
                self.smoothing.last_hrtf_yaw = self.smoothing.head_yaw_deg.current();
                self.smoothing.last_hrtf_pitch = self.smoothing.head_pitch_deg.current();
                self.smoothing.last_hrtf_roll = self.smoothing.head_roll_deg.current();
                self.spawn_hrtf_update_thread();
            } else {
                self.shutdown_hrtf_update_thread();
                self.config.hrtf_path = new_path;
                self.state.store(self.default_hrtf_state());
                self.smoothing.last_hrtf_yaw = 0.0;
                self.smoothing.last_hrtf_pitch = 0.0;
                self.smoothing.last_hrtf_roll = 0.0;
                self.spawn_hrtf_update_thread();
                self.sofa_delay_rebase_seconds = None;
            }

            self.publish_resource_data(self.resource_data.initialized);
            self.rebuild_cached_parameters();
            return Ok(());
        }
        if id.as_str() == "head_yaw_deg" {
            let v = val
                .as_float()
                .ok_or_else(|| "head_yaw_deg must be a float".to_string())?;
            if v.is_finite() {
                self.smoothing
                    .head_yaw_deg
                    .set_target(v.clamp(-180.0, 180.0));
            }
            self.rebuild_cached_parameters();
            return Ok(());
        }
        if id.as_str() == "head_pitch_deg" {
            let v = val
                .as_float()
                .ok_or_else(|| "head_pitch_deg must be a float".to_string())?;
            if v.is_finite() {
                self.smoothing
                    .head_pitch_deg
                    .set_target(v.clamp(-180.0, 180.0));
            }
            self.rebuild_cached_parameters();
            return Ok(());
        }
        if id.as_str() == "head_roll_deg" {
            let v = val
                .as_float()
                .ok_or_else(|| "head_roll_deg must be a float".to_string())?;
            if v.is_finite() {
                self.smoothing
                    .head_roll_deg
                    .set_target(v.clamp(-180.0, 180.0));
            }
            self.rebuild_cached_parameters();
            return Ok(());
        }
        if id.as_str() == "hrtf_database_dir" {
            let dir = val
                .as_string()
                .ok_or_else(|| "hrtf_database_dir must be a string".to_string())?
                .to_string();
            self.config.hrtf_database_dir.clone_from(&dir);
            if self.config.sample_rate > 0.0 && !dir.is_empty() {
                if let Some(best) = super::hrtf_database::best_match(
                    std::path::Path::new(&dir),
                    self.config.head_width_cm,
                    self.config.ear_height_cm,
                ) {
                    log::info!(
                        "[BinauralDecoder] hrtf_database_dir scan: best match = {}",
                        best.display()
                    );
                    self.config.hrtf_path = Some(best.clone());
                    let path_str = best.to_string_lossy().to_string();
                    return self.set_parameter(
                        ParameterId::from("hrtf_file"),
                        ParameterValue::String(path_str),
                    );
                }
                log::warn!(
                    "[BinauralDecoder] hrtf_database_dir '{dir}' contains no .sofa files"
                );
            }
            self.rebuild_cached_parameters();
            return Ok(());
        }
        if id.as_str() == "head_width_cm" {
            let v = val
                .as_float()
                .ok_or_else(|| "head_width_cm must be a float".to_string())?;
            if v.is_finite() && (10.0..=25.0).contains(&v) {
                self.config.head_width_cm = v;
                self.rebuild_cached_parameters();
                if self.config.sample_rate > 0.0 && !self.config.hrtf_database_dir.is_empty() {
                    let dir = self.config.hrtf_database_dir.clone();
                    if let Some(best) = super::hrtf_database::best_match(
                        std::path::Path::new(&dir),
                        self.config.head_width_cm,
                        self.config.ear_height_cm,
                    ) {
                        let path_str = best.to_string_lossy().to_string();
                        return self.set_parameter(
                            ParameterId::from("hrtf_file"),
                            ParameterValue::String(path_str),
                        );
                    }
                }
            }
            return Ok(());
        }
        if id.as_str() == "ear_height_cm" {
            let v = val
                .as_float()
                .ok_or_else(|| "ear_height_cm must be a float".to_string())?;
            if v.is_finite() && (4.0..=16.0).contains(&v) {
                self.config.ear_height_cm = v;
                self.rebuild_cached_parameters();
                if self.config.sample_rate > 0.0 && !self.config.hrtf_database_dir.is_empty() {
                    let dir = self.config.hrtf_database_dir.clone();
                    if let Some(best) = super::hrtf_database::best_match(
                        std::path::Path::new(&dir),
                        self.config.head_width_cm,
                        self.config.ear_height_cm,
                    ) {
                        let path_str = best.to_string_lossy().to_string();
                        return self.set_parameter(
                            ParameterId::from("hrtf_file"),
                            ParameterValue::String(path_str),
                        );
                    }
                }
            }
            return Ok(());
        }

        let idx = param_bridge::set_parameter(BN, &id, &val, |i, v| self.set_param_value(i, v))?;

        // Side effects based on parameter index
        match idx {
            7 => {
                // late_reverb_rt60
                self.room.fdn.set_room_params(
                    self.config.late_reverb_rt60,
                    self.config.late_reverb_damping,
                    1.0,
                    self.config.sample_rate,
                );
            }
            8 => {
                // late_reverb_damping
                self.room.fdn.set_room_params(
                    self.config.late_reverb_rt60,
                    self.config.late_reverb_damping,
                    1.0,
                    self.config.sample_rate,
                );
            }
            _ => {}
        }

        self.rebuild_cached_parameters();
        Ok(())
    }
    fn get_parameter(&self, id: &ParameterId) -> Option<ParameterValue> {
        // Parameters not in PARAMS — handle separately
        if id.as_str() == "crossfade_ms" {
            return Some(ParameterValue::Float(self.config.crossfade_ms));
        }
        if id.as_str() == "sofa_file" || id.as_str() == "hrtf_file" {
            let path_str = self
                .config
                .hrtf_path
                .as_ref()
                .and_then(|p| p.to_str())
                .unwrap_or("")
                .to_string();
            return Some(ParameterValue::String(path_str));
        }
        if id.as_str() == "head_yaw_deg" {
            return Some(ParameterValue::Float(self.smoothing.head_yaw_deg.target()));
        }
        if id.as_str() == "head_pitch_deg" {
            return Some(ParameterValue::Float(
                self.smoothing.head_pitch_deg.target(),
            ));
        }
        if id.as_str() == "head_roll_deg" {
            return Some(ParameterValue::Float(self.smoothing.head_roll_deg.target()));
        }
        if id.as_str() == "hrtf_database_dir" {
            return Some(ParameterValue::String(
                self.config.hrtf_database_dir.clone(),
            ));
        }
        if id.as_str() == "head_width_cm" {
            return Some(ParameterValue::Float(self.config.head_width_cm));
        }
        if id.as_str() == "ear_height_cm" {
            return Some(ParameterValue::Float(self.config.ear_height_cm));
        }
        param_bridge::get_parameter(BN, id, |i| self.param_value(i))
    }
    fn initialize(&mut self, sr: f64) -> PluginResult<()> {
        if !sr.is_finite() || sr <= 0.0 {
            return Err("sample rate must be finite and greater than zero".to_string());
        }
        // Validate the candidate file before changing live clocks or DSP history.
        // Later unrelated filter-preparation errors retain their existing behavior.
        let mut candidate_path = self.config.hrtf_path.clone();
        // If a database directory is configured, scan it now and pick the best
        // match.  This overrides any hrtf_path that was set individually.
        if !self.config.hrtf_database_dir.is_empty() {
            let dir = std::path::Path::new(&self.config.hrtf_database_dir);
            match super::hrtf_database::best_match(
                dir,
                self.config.head_width_cm,
                self.config.ear_height_cm,
            ) {
                Some(best) => {
                    log::info!(
                        "[BinauralDecoder] HRTF database scan: selected '{}'",
                        best.display()
                    );
                    candidate_path = Some(best);
                }
                None => {
                    log::warn!(
                        "[BinauralDecoder] HRTF database dir '{}' contains no .sofa files; \
                         falling back to hrtf_path",
                        self.config.hrtf_database_dir
                    );
                }
            }
        }

        let prepared_sofa = if let Some(p) = &candidate_path {
            let loaded = load_sofa(p)?;
            let delay_rebase_seconds = loaded.delay_rebase_seconds;
            let mut sofa = loaded.data;
            if sofa.sample_rate != sr {
                super::hrtf::resample_sofa(&mut sofa, sr)?;
            }
            self.validate_hrtf_design_ir(sofa.ir_length)?;
            super::hrtf::validate_prepared_hrtf_storage(
                sofa.num_measurements,
                self.config.fft_size,
            )?;
            Some((sofa, delay_rebase_seconds))
        } else {
            None
        };
        self.config.hrtf_path = candidate_path;
        enable_ftz_daz();
        self.config.sample_rate = sr;
        self.smoothing.externalization.set_time(50.0, sr);
        self.smoothing.head_yaw_deg.set_time(10.0, sr);
        self.smoothing.head_pitch_deg.set_time(10.0, sr);
        self.smoothing.head_roll_deg.set_time(10.0, sr);
        self.room.fdn.set_room_params(
            self.config.late_reverb_rt60,
            self.config.late_reverb_damping,
            1.0,
            sr,
        );
        self.room.fdn.reset();

        // Initialize RTPGHI processors for spectral crossfade mode
        self.crossfade.rtpghi_left = Some(RtpghiProcessor::new(
            self.fft.fft_r2c.len(),
            self.config.hop_size,
        ));
        self.crossfade.rtpghi_right = Some(RtpghiProcessor::new(
            self.fft.fft_r2c.len(),
            self.config.hop_size,
        ));
        // Ensure magnitude/phase scratch buffers are correctly sized
        self.crossfade
            .crossfade_mag_left
            .resize(self.config.freq_size, 0.0);
        self.crossfade
            .crossfade_mag_right
            .resize(self.config.freq_size, 0.0);
        self.crossfade
            .crossfade_phase_left
            .resize(self.config.freq_size, 0.0);
        self.crossfade
            .crossfade_phase_right
            .resize(self.config.freq_size, 0.0);
        let (f, g) = super::filter::compute_lfe_filter(
            self.config.fft_size,
            sr,
            self.config.lfe_crossover,
            self.config.lfe_distance,
            self.config.lfe_level,
        );
        self.coefficients.lfe_lowpass_filter =
            super::filter::linear_convolution_spectrum(f, &self.fft.hrtf_c2r, &self.fft.fft_r2c);
        self.coefficients.lfe_gain = g;
        self.room.cached_reflections = vec![Vec::new(); self.config.input_channels];
        if let Some(srir_path) = &self.config.srir_file {
            // SSIR-based measured room reflections
            match super::room::calculate_reflections_from_srir(srir_path, sr) {
                Ok(refs) => {
                    log::info!(
                        "[BinauralDecoder] SSIR: detected {} reflections from '{}'",
                        refs.len(),
                        srir_path.display()
                    );
                    for &channel in &self.coefficients.main_channels {
                        self.room.cached_reflections[channel].clone_from(&refs);
                    }
                }
                Err(e) => {
                    log::warn!(
                        "[BinauralDecoder] Failed to load SRIR '{}': {}. Falling back to ISM.",
                        srir_path.display(),
                        e
                    );
                    let refs = super::room::calculate_reflections(
                        &self.config.room_model,
                        self.config.speaker_config,
                        sr,
                    );
                    for (ch, cr) in refs.into_iter().enumerate() {
                        if !self.coefficients.lfe_channels.contains(&ch) {
                            self.room.cached_reflections[ch] = cr;
                        }
                    }
                }
            }
        } else {
            // Synthetic ISM room model (existing behavior)
            let refs = super::room::calculate_reflections(
                &self.config.room_model,
                self.config.speaker_config,
                sr,
            );
            for (ch, cr) in refs.into_iter().enumerate() {
                if !self.coefficients.lfe_channels.contains(&ch) {
                    self.room.cached_reflections[ch] = cr;
                }
            }
        }

        // AL2: Clamp reflection delay_samples to the safe causal history of the
        // delay line. Because `reflection_write_pos` runs up to `fft_size +
        // hop_size` samples ahead of `reflection_read_pos`, delays beyond
        // `delay_size - (fft_size + hop_size)` would wrap into unread future
        // input and emit non-causal reflections.
        let max_delay = self.max_reflection_delay_samples();
        for refl in self.room.cached_reflections.iter_mut().flatten() {
            if refl.delay_samples > max_delay {
                log::warn!(
                    "[BinauralDecoder] Reflection delay {} samples exceeds delay-line capacity {}; \
                     clamping. Increase delay_size for rooms with reflections > {:.0} ms.",
                    refl.delay_samples,
                    max_delay,
                    max_delay as f32 / sr as f32 * 1000.0,
                );
                refl.delay_samples = max_delay;
            }
        }

        let head = (
            self.smoothing.head_yaw_deg.current(),
            self.smoothing.head_pitch_deg.current(),
            self.smoothing.head_roll_deg.current(),
        );
        for reflection in self.room.cached_reflections.iter_mut().flatten() {
            let (az, _) = Self::rotate_speaker_position(
                reflection.azimuth_deg,
                reflection.elevation_deg,
                head.0,
                head.1,
                head.2,
            );
            let (left, right) = super::room::azimuth_to_pan_gains(az.to_radians());
            reflection.left_gain = left;
            reflection.right_gain = right;
        }
        if let Some((sofa, delay_rebase_seconds)) = prepared_sofa {
            let design_bins = self.config.fft_size / 2 + 1;
            let mut filters =
                vec![vec![Complex::new(0.0, 0.0); design_bins * 2]; self.config.input_channels];
            for spk in self.config.speaker_config.speakers {
                let ch = spk.channel;
                if ch >= self.config.input_channels || self.coefficients.lfe_channels.contains(&ch)
                {
                    continue;
                }
                let tgt = self.source_for_current_head(spk.azimuth, spk.elevation);
                let (near, gains) = super::hrtf::find_hrtf_neighbors(&sofa, &tgt);
                let (l_fft, r_fft) = super::hrtf::interpolate_hrtf_frequency_domain(
                    &near,
                    &gains,
                    &sofa,
                    self.config.fft_size,
                    sr,
                    &self.fft.hrtf_r2c,
                    self.config.near_field_strength,
                    tgt.azimuth,
                    tgt.elevation,
                );
                filters[ch][..design_bins].copy_from_slice(&l_fft[..design_bins]);
                filters[ch][design_bins..].copy_from_slice(&r_fft[..design_bins]);
            }
            super::hrtf::normalize_hrtf_gains(
                &mut filters,
                &self.coefficients.lfe_channels,
                design_bins,
                self.config.input_channels,
            );
            let eq = if self.config.diffuse_field_eq {
                Some(
                    super::filter::compute_diffuse_field_eq(
                        &sofa,
                        self.config.fft_size,
                        sr,
                        &self.fft.hrtf_r2c,
                    )
                    .map_err(|e| format!("Diffuse field EQ calculation failed: {e}"))?,
                )
            } else {
                None
            };
            // Pre-compute per-reflection HRTF filters for SSIR reflections
            for refl in self.room.cached_reflections.iter_mut().flatten() {
                if refl.hrtf_filter.is_some() {
                    continue;
                }
                let (az, el) = Self::rotate_speaker_position(
                    refl.azimuth_deg,
                    refl.elevation_deg,
                    head.0,
                    head.1,
                    head.2,
                );
                let tgt = sotf_host::sofa::SourcePosition::new(az, el, 1.0);
                let (near, gains_vbap) = super::hrtf::find_hrtf_neighbors(&sofa, &tgt);
                let (l_fft, r_fft) = super::hrtf::interpolate_hrtf_frequency_domain(
                    &near,
                    &gains_vbap,
                    &sofa,
                    self.config.fft_size,
                    sr,
                    &self.fft.hrtf_r2c,
                    0.0, // no near-field for reflections
                    tgt.azimuth,
                    tgt.elevation,
                );
                refl.hrtf_filter =
                    Some(super::room::ReflectionHrtf::from_freq_domain(l_fft, r_fft));
            }

            let filters = Self::linearize_filters(filters, eq.as_ref(), &self.fft);
            let new_state = Arc::new(BinauralState {
                hrtf_filters_freq: filters,
                design_diffuse_field_eq: eq,
                reflection_gains: None,
                _hrtf_data: Some(Arc::new(sofa)),
            });
            // Retire the old immutable worker epoch before committing its
            // replacement. Fallible filter preparation above retains its worker.
            self.shutdown_hrtf_update_thread();
            self.state.store(new_state.clone());
            self.crossfade.current_state_snapshot = new_state;
            self.sofa_delay_rebase_seconds = Some(delay_rebase_seconds);
            // Clear any in-progress crossfade on re-initialize
            self.crossfade.crossfade_prev_state = None;
            self.crossfade.crossfade_remaining = 0;
        } else {
            self.sofa_delay_rebase_seconds = None;
        }

        self.rebuild_reflection_groups();

        // Start the background HRTF rotation worker now that the SOFA (if any)
        // is loaded and the shared state is initialized for `head`.
        self.spawn_hrtf_update_thread();
        self.smoothing.last_hrtf_yaw = head.0;
        self.smoothing.last_hrtf_pitch = head.1;
        self.smoothing.last_hrtf_roll = head.2;

        self.reset_state();
        self.publish_resource_data(true);
        Ok(())
    }
    fn get_data(&self) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        Some(self.resource_data.clone())
    }
    fn reset(&mut self) {
        self.reset_state();
    }
    fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
    ) -> Result<usize, String> {
        if context.num_frames > 0 && self.drain.remaining.is_some() {
            return Err("BinauralDecoder: reset before processing input after drain".into());
        }
        let frames = self.process_stream(input, output, context)?;
        self.drain.has_input |= context.num_frames > 0;
        Ok(frames)
    }

    fn drain_output_frames_max(&self) -> usize {
        self.config.hop_size
    }

    fn drain_call_bound(&self) -> Option<std::num::NonZeroU64> {
        if !self.drain.has_input || self.drain.remaining == Some(0) {
            return std::num::NonZeroU64::new(1);
        }
        let hop = self.config.hop_size;
        if hop == 0 {
            return None;
        }
        let remaining = self
            .drain
            .remaining
            .unwrap_or_else(|| self.drain_tail_frames());
        std::num::NonZeroU64::new(u64::try_from(remaining.div_ceil(hop).max(1)).ok()?)
    }

    fn drain(
        &mut self,
        output: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<PluginDrainResult> {
        self.validate_clock(context)?;
        if !self.drain.has_input || self.drain.remaining == Some(0) {
            return Ok(PluginDrainResult::COMPLETE);
        }
        if output.is_empty() || !output.len().is_multiple_of(2) {
            return Err("BinauralDecoder drain requires complete stereo frames".into());
        }

        let remaining = self
            .drain
            .remaining
            .unwrap_or_else(|| self.drain_tail_frames());
        self.drain.remaining = Some(remaining);
        let frames = remaining.min(output.len() / 2).min(self.config.hop_size);
        let mut drain_context = *context;
        drain_context.num_frames = frames;
        // Move the preallocated zero buffer out temporarily to borrow the DSP.
        // mem::take creates an empty Vec without allocating or freeing storage.
        let silence = std::mem::take(&mut self.drain.silence);
        let result = self.process_stream(
            &silence[..frames * self.config.input_channels],
            &mut output[..frames * 2],
            &drain_context,
        );
        self.drain.silence = silence;
        result?;
        let remaining = remaining - frames;
        self.drain.remaining = Some(remaining);
        if remaining == 0 {
            self.room.fdn.reset();
        }
        Ok(PluginDrainResult {
            frames,
            complete: remaining == 0,
        })
    }

    fn latency_samples(&self) -> usize {
        self.config.fft_size
    }
}

impl BinauralDecoderPlugin {
    fn drain_tail_frames(&self) -> usize {
        let n = self.config.fft_size;
        let hop = self.config.hop_size;
        let padding = (hop - self.input.input_fill) % hop;
        // A complete causal design FIR has N samples. The last accepted
        // source sample can excite tap N-1 even in a partial final hop.
        let mut transform_tail = n + n - 1;
        // Preserve already synthesized 2N spectral frames even if the caller
        // switches back to linear mode immediately before EOF.
        transform_tail = transform_tail.max(self.output.spectral_tail_remaining);
        if self.config.crossfade_mode_index == 1 && self.crossfade.crossfade_remaining > 0 {
            // Completing a partial source hop may synthesize one more 2N
            // spectral frame. Later all-zero hops add no finite input support.
            transform_tail = transform_tail.max(n + self.fft.fft_r2c.len() - hop + padding);
        }
        // Reflection taps read original source channels and have scalar ear
        // gains, so their support is the source delay (no extra HRIR tail).
        let reflection_delay = self
            .room
            .reflection_groups
            .iter()
            .map(|group| group.delay_samples)
            .max()
            .unwrap_or(0);
        let finite_tail = transform_tail.max(n + reflection_delay);
        // Recursive reverb has no finite support. This is an explicit render
        // cap, not a guaranteed residual level or an exact completion time.
        let reverb_tail = if self.config.late_reverb_enabled {
            (3.0 * f64::from(self.config.late_reverb_rt60) * self.config.sample_rate).ceil()
                as usize
        } else {
            0
        };
        finite_tail.saturating_add(reverb_tail)
    }

    fn validate_clock(&self, context: &ProcessContext) -> PluginResult<()> {
        if context.sample_rate != self.config.sample_rate {
            return Err(format!(
                "BinauralDecoder sample-rate mismatch: prepared at {} Hz, context is {} Hz",
                self.config.sample_rate, context.sample_rate
            ));
        }
        Ok(())
    }

    fn request_head_rotation(&mut self) {
        let yaw = self.smoothing.head_yaw_deg.current();
        let pitch = self.smoothing.head_pitch_deg.current();
        let roll = self.smoothing.head_roll_deg.current();
        let angle_changed = angular_delta(self.smoothing.last_hrtf_yaw, yaw).abs() > 0.5
            || angular_delta(self.smoothing.last_hrtf_pitch, pitch).abs() > 0.5
            || angular_delta(self.smoothing.last_hrtf_roll, roll).abs() > 0.5;
        if angle_changed && self.drain.remaining.is_none() {
            // Request a background recomputation instead of blocking the audio
            // thread. The update thread will store the new state; process_audio_block
            // detects the change and crossfades. A full wakeup channel already
            // guarantees a worker visit; the atomic mailbox still takes the
            // newest pose rather than retaining the queued pose.
            let sent = if let Some(tx) = &self.hrtf_update_tx {
                self.head_requests.publish((yaw, pitch, roll));
                match tx.try_send((yaw, pitch, roll)) {
                    Ok(()) | Err(TrySendError::Full(_)) => true,
                    Err(TrySendError::Disconnected(_)) => false,
                }
            } else {
                false
            };
            if sent {
                self.smoothing.last_hrtf_yaw = yaw;
                self.smoothing.last_hrtf_pitch = pitch;
                self.smoothing.last_hrtf_roll = roll;
            }
        }
    }

    fn process_stream(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
    ) -> Result<usize, String> {
        self.validate_clock(context)?;
        let nf = context.num_frames;
        validate_interleaved_io(
            "BinauralDecoder",
            nf,
            self.config.input_channels,
            2,
            input.len(),
            output.len(),
        )?;

        let mut ip = 0;
        let mut op = 0;
        let mask = self.output.output_accumulator_mask;
        let n = self.config.fft_size;
        while op < nf {
            if ip < nf {
                // Complete one source hop before requesting/preparing its HRTF.
                // Reading a whole callback ahead would use future head angles.
                let to_copy = (self.config.hop_size - self.input.input_fill).min(nf - ip);
                self.output.spectral_tail_remaining =
                    self.output.spectral_tail_remaining.saturating_sub(to_copy);
                let input_mask = n - 1;
                for ch in 0..self.config.input_channels {
                    let off = ch * n;
                    for i in 0..to_copy {
                        let ring_pos = (self.input.write_pos + i) & input_mask;
                        self.input.input_buffer[off + ring_pos] =
                            input[(ip + i) * self.config.input_channels + ch];
                    }
                }
                for i in 0..to_copy {
                    let write_pos =
                        (self.room.reflection_write_pos + i) & self.room.reflection_delay_mask;
                    let src = &input[(ip + i) * self.config.input_channels
                        ..(ip + i + 1) * self.config.input_channels];
                    let dst = &mut self.room.reflection_delay_line[write_pos
                        * self.config.input_channels
                        ..(write_pos + 1) * self.config.input_channels];
                    dst.copy_from_slice(src);
                }
                self.room.reflection_write_pos =
                    (self.room.reflection_write_pos + to_copy) & self.room.reflection_delay_mask;
                self.input.input_fill += to_copy;
                self.input.write_pos = (self.input.write_pos + to_copy) & input_mask;
                ip += to_copy;
                if self.drain.remaining.is_none() {
                    // Advance in identical sample steps across callback splits.
                    // Partial-hop automation then affects only future samples.
                    for _ in 0..to_copy {
                        self.smoothing.head_yaw_deg.advance();
                        self.smoothing.head_pitch_deg.advance();
                        self.smoothing.head_roll_deg.advance();
                    }
                }
            }
            while self.input.input_fill >= self.config.hop_size {
                self.request_head_rotation();
                self.process_audio_block();
                self.input.read_pos = (self.input.read_pos + self.config.hop_size) & (n - 1);
                self.input.input_fill -= self.config.hop_size;
            }

            // Advance only through accepted source time. Consume each hop's
            // available output before accepting an unbounded callback's next
            // hops, so future contributions cannot wrap the bounded ring.
            let available = ip - op;
            if available == 0 {
                continue;
            }

            // Do not expose output generated from the initial frame until the
            // declared fixed latency has elapsed.  This is deliberately
            // drained by output sample count rather than by FFT-hop count:
            // callbacks may be smaller than a hop or larger than an FFT
            // frame, and both cases must observe the same absolute delay.
            if self.output.latency_filled < self.config.fft_size {
                let to_zero = (self.config.fft_size - self.output.latency_filled).min(available);
                let zero_end = (op + to_zero) * 2;
                output[op * 2..zero_end].fill(0.0);
                self.output.latency_filled += to_zero;
                op += to_zero;
                continue;
            }

            let to_drain = self.output.output_accumulator_fill.min(available);
            if to_drain > 0 {
                let drain_slice = &mut output[op * 2..(op + to_drain) * 2];
                for i in 0..to_drain {
                    let ri = (self.output.output_read_position + i) & mask;
                    // The four-hop Hann overlap-add leaves a small finite-
                    // precision residue after a signal has fully drained.
                    // Suppress only this well-below-floor residue so a reset
                    // or a sustained silence has an exact zero contract.
                    const RESIDUAL_FLOOR: f32 = 1.0e-5;
                    let left = self.output.output_accumulator[ri * 2];
                    let right = self.output.output_accumulator[ri * 2 + 1];
                    drain_slice[i * 2] = if left.abs() < RESIDUAL_FLOOR {
                        0.0
                    } else {
                        left
                    };
                    drain_slice[i * 2 + 1] = if right.abs() < RESIDUAL_FLOOR {
                        0.0
                    } else {
                        right
                    };
                    self.output.output_accumulator[ri * 2] = 0.0;
                    self.output.output_accumulator[ri * 2 + 1] = 0.0;
                }
                self.apply_reflections(drain_slice, to_drain);
                // Phase 4E: Apply late reverb FDN to output
                if self.config.late_reverb_enabled {
                    let mix = self.config.late_reverb_mix;
                    for i in 0..to_drain {
                        let l = drain_slice[i * 2];
                        let r = drain_slice[i * 2 + 1];
                        let (rl, rr) = self.room.fdn.process_stereo(l, r);
                        drain_slice[i * 2] = l * (1.0 - mix) + rl * mix;
                        drain_slice[i * 2 + 1] = r * (1.0 - mix) + rr * mix;
                    }
                }
                self.output.output_read_position =
                    (self.output.output_read_position + to_drain) & mask;
                self.output.output_accumulator_fill -= to_drain;
                op += to_drain;
            } else if ip >= nf {
                for i in op..nf {
                    output[i * 2] = 0.0;
                    output[i * 2 + 1] = 0.0;
                }
                op = nf;
            } else {
                break;
            }
        }
        self.smoothing.externalization.next_n(nf);
        Ok(op)
    }
}

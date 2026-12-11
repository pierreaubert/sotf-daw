use super::band_expander::BandExpander;
use super::band_expander_params::BandExpanderParams;
use super::misc::MAX_BLOCK_FRAMES;
use super::misc::MAX_LOOKAHEAD_MS;
use super::misc::parse_detection_mode;
use super::multiband_expander_data::MultibandExpanderData;
use super::spectral_bin_state::SpectralBinState;
use super::spectral_state::SpectralBandInfo;
use super::spectral_state::SpectralState;
use super::types::GateState;
use super::types::MultibandExpanderPluginParams;
use crate::params::{BAND_TEMPLATE as MEB, GLOBAL_PARAMS as ME, PARAMS as SINGLE_PARAMS};
use math_audio_dsp::fast_math::{fast_log10, fast_pow10};
use rustfft::num_complex::Complex;
use sotf_host::LookaheadBuffer;
use sotf_host::analyzer::RealTimeCache;
use sotf_host::auto_makeup::MeasuredMakeup;
use sotf_host::detector::{DetectionMode, LevelDetector};
use sotf_host::lr4_crossover::Lr4Crossover;
use sotf_host::param_bridge;
use sotf_host::param_specs::UpdateMode;
use sotf_host::param_specs::find_by_key as pk;
use sotf_host::parameters::{Parameter, ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::parametric_plugin::{ParameterSchema, ParameterSet};
use sotf_host::plugin::{
    PluginCompileMetadata, PluginCostClass, PluginDrainResult, PluginInfo, PluginResult,
    ProcessContext, TailLength,
};
use sotf_host::simd::{enable_ftz_daz, flush_denormals_inplace};
use sotf_host::smoothing::{LogSmoother, Smoother};
use std::any::Any;
use std::sync::Arc;

/// Bounds work in each finite-stream drain call without additional scratch.
const MAX_DRAIN_FRAMES: usize = 256;

pub struct MultibandExpanderPlugin {
    pub(super) channels: usize,
    pub(super) sample_rate: f64,
    has_input: bool,
    drain_remaining: Option<usize>,
    initialized: bool,
    pub(super) num_bands: usize,
    pub(super) _crossover_preset: i32,
    pub(super) crossover_frequencies: Vec<f32>,
    pub(super) threshold_db: f32,
    pub(super) ratio: f32,
    pub(super) attack_ms: f32,
    pub(super) release_ms: f32,
    pub(super) knee_db: f32,
    pub(super) range_db: f32,
    pub(super) hysteresis_db: f32,
    pub(super) hold_ms: f32,
    pub(super) link_channels: bool,
    pub(super) mix: f32,
    pub(super) detection_mode: String,
    pub(super) lookahead_ms: f32,
    /// Sidechain high-pass frequency (single-band compatibility, not yet applied to DSP)
    pub(super) sidechain_hpf_hz: f32,
    pub(super) sidechain_hpf_x1: Vec<f32>,
    pub(super) sidechain_hpf_y1: Vec<f32>,
    pub(super) detector_frame: Vec<f32>,
    /// Per-band, per-channel lookahead delay buffers.
    pub(super) lookahead_buffers: Vec<Vec<LookaheadBuffer>>,
    /// Per-channel lookahead delay for the dry path (time-domain mode).
    /// When lookahead is active the wet path is delayed; this buffer delays
    /// the dry signal by the same amount to keep them time-aligned.
    pub(super) dry_lookahead_buffers: Vec<LookaheadBuffer>,
    /// Processing mode: "`time_domain`" or "spectral"
    pub(super) processing_mode: String,
    pub(super) band_params: Vec<BandExpanderParams>,
    // Double precision avoids low-cutoff coefficient quantization at high sample rates.
    pub(super) crossover_points: Vec<Lr4Crossover<f64>>,
    /// Per-band phase-compensating allpass filters (LP+HP of higher LR4 crossovers)
    /// so 3+ band reconstructions sum to an exact flat allpass response.
    pub(super) allpass_compensators: Vec<Vec<Lr4Crossover<f64>>>,
    pub(super) band_expanders: Vec<BandExpander>,
    pub(super) band_buffers: Vec<f32>,
    pub(super) band_levels_db: Vec<f32>,
    pub(super) dry_buffer: Vec<f32>,
    pub(super) threshold_smoother: Smoother,
    pub(super) mix_smoother: Smoother,
    /// Exact per-frame global threshold/mix values for band-major processing.
    pub(super) automation_values: Vec<[f32; 2]>,
    pub(super) xover_smoothers: Vec<LogSmoother>,

    /// Per-band measured auto-makeup gain trackers.
    pub(super) measured_makeups: Vec<MeasuredMakeup>,

    /// Per-band, per-channel level detectors for RMS mode.
    pub(super) level_detectors: Vec<Vec<LevelDetector>>,

    // Internal flattened monitoring buffers
    pub(super) attenuation_flattened: Vec<f32>,
    pub(super) is_open_buffer: Vec<bool>,
    pub(super) cache: RealTimeCache<MultibandExpanderData>,
    pub(super) cache_update_counter: usize,
    pub(super) cached_parameters: Vec<Parameter>,

    /// State for spectral processing mode (None when in `time_domain` mode)
    pub(super) spectral: Option<SpectralState>,
    #[cfg(feature = "qa")]
    denoising: Option<Box<crate::denoising::DenoisingState>>,
}

impl MultibandExpanderPlugin {
    /// Prepare an explicit experimental denoising mode before accepting audio.
    ///
    /// No model means exact classical fallback. Configuration allocates only on
    /// the control thread. The ordinary dynamics mode remains the default.
    ///
    /// # Errors
    /// Requires initialized mono/stereo spectral mode with no accepted input.
    #[cfg(feature = "qa")]
    pub fn configure_denoising(
        &mut self,
        model: Option<crate::denoising::DenoisingMask>,
    ) -> PluginResult<()> {
        if !self.initialized
            || self.has_input
            || self.spectral.is_none()
            || !(1..=2).contains(&self.channels)
        {
            return Err(
                "prepare denoising before input in initialized mono/stereo spectral mode".into(),
            );
        }
        self.denoising = Some(Box::new(crate::denoising::DenoisingState::new(model)));
        Ok(())
    }

    /// Read linked source-bin selection counters without allocation.
    #[cfg(feature = "qa")]
    pub fn denoising_counters(&self) -> Option<crate::denoising::DenoisingCounters> {
        self.denoising.as_ref().map(|mode| mode.counters())
    }

    /// Inspect actual synthesis gains, Hann window and rendered hop count.
    ///
    /// Gains use channel-major bin order. Rendered hops include frozen EOF
    /// continuation, while denoising source counters exclude that continuation.
    #[cfg(feature = "qa")]
    pub fn spectral_synthesis_snapshot(&self) -> Option<(usize, &[f32], &[f32])> {
        self.spectral.as_ref().map(|ss| {
            (
                ss.rendered_hops,
                ss.synthesis_gains.as_slice(),
                ss.analysis_window.as_slice(),
            )
        })
    }

    /// Inspect independent classical spectral attenuation histories for qualification.
    #[cfg(feature = "qa")]
    pub fn classical_spectral_envelopes(&self) -> Option<impl Iterator<Item = f32> + '_> {
        self.spectral
            .as_ref()
            .map(|ss| ss.bin_states.iter().flatten().map(|s| s.envelope_db))
    }

    #[must_use]
    pub fn new(channels: usize) -> Self {
        Self::with_params(channels, Default::default())
    }
    #[must_use]
    pub fn with_params(channels: usize, params: MultibandExpanderPluginParams) -> Self {
        let nb = if params.num_bands == 1 {
            1
        } else {
            params.num_bands.clamp(
                pk(ME, "num_bands").min_f64() as usize,
                pk(ME, "num_bands").max_f64() as usize,
            )
        };
        let sr = 44_100.0;
        let default_xfs = [200.0f32, 2000.0, 8000.0, 12000.0];
        let mut xfs = params.crossover_frequencies.clone();
        for (i, &d) in default_xfs.iter().enumerate() {
            if xfs.get(i).is_none_or(|&v| v == 0.0) {
                if i < xfs.len() {
                    xfs[i] = d;
                } else {
                    xfs.push(d);
                }
            }
        }
        while xfs.len() < 4 {
            xfs.push(default_xfs[xfs.len()]);
        }
        let ratio = if params.ratio == 0.0 {
            2.0
        } else {
            params.ratio
        };
        let attack_ms = if params.attack_ms == 0.0 {
            1.0
        } else {
            params.attack_ms
        };
        let release_ms = if params.release_ms == 0.0 {
            100.0
        } else {
            params.release_ms
        };
        let mut bexps = Vec::with_capacity(nb);
        for _ in 0..nb {
            bexps.push(BandExpander {
                envelope: vec![0.0; channels],
                peak_env: vec![0.0; channels],
                gate_state: vec![GateState::Open; channels],
                hold_counter: vec![0; channels],
                attack_coeff: 0.0,
                release_coeff: 0.0,
            });
        }

        let mut band_params = params.bands;
        while band_params.len() < nb {
            band_params.push(BandExpanderParams::default());
        }

        // Apply single-band aliases to band 0
        if let Some(am) = params.auto_makeup
            && let Some(bp) = band_params.first_mut()
        {
            bp.auto_makeup = am;
        }
        if let Some(mam) = params.measured_auto_makeup
            && let Some(bp) = band_params.first_mut()
        {
            bp.measured_auto_makeup = mam;
        }

        let measured_makeups = (0..nb).map(|_| MeasuredMakeup::new(1000.0, sr)).collect();

        let det_mode_str = if params.detection_mode.is_empty() {
            "peak"
        } else {
            &params.detection_mode
        }
        .to_ascii_lowercase();
        let det_mode = parse_detection_mode(&det_mode_str).unwrap_or(DetectionMode::Peak);
        let level_detectors = (0..nb)
            .map(|_| {
                (0..channels)
                    .map(|_| LevelDetector::new(det_mode, sr))
                    .collect()
            })
            .collect();

        let mode_str = if params.processing_mode.is_empty() {
            "time_domain"
        } else {
            params.processing_mode.as_str()
        }
        .to_ascii_lowercase();

        let spectral = if mode_str == "spectral" {
            let fft_size = 1024;
            let mut ss = SpectralState::new(fft_size, channels, sr, &xfs, nb);
            ss.update_band_coefficients(nb, &band_params, attack_ms, release_ms, sr);
            Some(ss)
        } else {
            None
        };

        let mut p = Self {
            channels,
            sample_rate: sr,
            has_input: false,
            drain_remaining: None,
            initialized: false,
            num_bands: nb,
            _crossover_preset: params.crossover_preset,
            crossover_frequencies: xfs.clone(),
            threshold_db: params.threshold_db,
            ratio,
            attack_ms,
            release_ms,
            knee_db: params.knee_db,
            range_db: params.range_db,
            hysteresis_db: params.hysteresis_db,
            hold_ms: params.hold_ms,
            link_channels: params.link_channels,
            mix: params.mix,
            detection_mode: det_mode_str,
            lookahead_ms: params.lookahead_ms.clamp(0.0, MAX_LOOKAHEAD_MS),
            sidechain_hpf_hz: params.sidechain_hpf_hz.unwrap_or(80.0),
            sidechain_hpf_x1: vec![0.0; nb * channels],
            sidechain_hpf_y1: vec![0.0; nb * channels],
            detector_frame: vec![0.0; channels],
            lookahead_buffers: (0..nb)
                .map(|_| {
                    (0..channels)
                        .map(|_| LookaheadBuffer::from_ms(MAX_LOOKAHEAD_MS, sr, 1))
                        .collect()
                })
                .collect(),
            dry_lookahead_buffers: (0..channels)
                .map(|_| LookaheadBuffer::from_ms(MAX_LOOKAHEAD_MS, sr, 1))
                .collect(),
            processing_mode: mode_str,
            band_params,
            crossover_points: Vec::new(),
            allpass_compensators: Vec::new(),
            band_expanders: bexps,
            band_buffers: Vec::new(),
            band_levels_db: vec![0.0; nb],
            dry_buffer: Vec::new(),
            threshold_smoother: Smoother::new(params.threshold_db, 20.0, sr),
            mix_smoother: Smoother::new(params.mix, 20.0, sr),
            automation_values: Vec::new(),
            xover_smoothers: xfs.iter().map(|&f| LogSmoother::new(f, 50.0, sr)).collect(),
            measured_makeups,
            level_detectors,
            attenuation_flattened: vec![0.0; nb * channels],
            is_open_buffer: vec![false; nb],
            cache: RealTimeCache::new(MultibandExpanderData::new(nb, channels)),
            cache_update_counter: 0,
            cached_parameters: Vec::new(),
            spectral,
            #[cfg(feature = "qa")]
            denoising: None,
        };
        p.build_crossovers();
        p.update_coefficients();
        p.update_lookahead_delay();
        p.rebuild_cached_parameters();
        p
    }

    /// Get the f64 value of parameter at `GLOBAL_PARAMS` index.
    /// Order must match `params::GLOBAL_PARAMS` exactly.
    pub(super) fn param_value(&self, index: usize) -> Option<f64> {
        match index {
            0 => Some(self.num_bands as f64),                       // num_bands
            1 => Some(f64::from(self._crossover_preset)),               // crossover_preset
            2 => Some(f64::from(self.crossover_frequencies[0])),        // crossover_freq_1
            3 => Some(f64::from(self.crossover_frequencies[1])),        // crossover_freq_2
            4 => Some(f64::from(self.crossover_frequencies[2])),        // crossover_freq_3
            5 => Some(f64::from(self.crossover_frequencies[3])),        // crossover_freq_4
            6 => Some(f64::from(self.threshold_db)),                    // threshold
            7 => Some(f64::from(self.ratio)),                           // ratio
            8 => Some(f64::from(self.attack_ms)),                       // attack
            9 => Some(f64::from(self.release_ms)),                      // release
            10 => Some(f64::from(self.range_db)),                       // range
            11 => Some(f64::from(self.knee_db)),                        // knee
            12 => Some(f64::from(self.hysteresis_db)),                  // hysteresis
            13 => Some(f64::from(self.hold_ms)),                        // hold
            14 => Some(f64::from(self.mix)),                            // mix
            15 => Some(if self.link_channels { 1.0 } else { 0.0 }), // link_channels
            16 => {
                // detection_mode
                let idx = i32::from(self.detection_mode == "rms");
                Some(f64::from(idx))
            }
            17 => Some(f64::from(self.lookahead_ms)), // lookahead_ms
            _ => None,
        }
    }

    /// Set the f64 value of parameter at `GLOBAL_PARAMS` index.
    /// Order must match `params::GLOBAL_PARAMS` exactly.
    pub(super) fn set_param_value(&mut self, index: usize, value: f64) {
        match index {
            0 => self.num_bands = ME[0].clamp_f64(value) as usize, // num_bands
            1 => self._crossover_preset = ME[1].clamp_f64(value) as i32, // crossover_preset
            2 => self.crossover_frequencies[0] = ME[2].clamp_f64(value) as f32, // crossover_freq_1
            3 => self.crossover_frequencies[1] = ME[3].clamp_f64(value) as f32, // crossover_freq_2
            4 => self.crossover_frequencies[2] = ME[4].clamp_f64(value) as f32, // crossover_freq_3
            5 => self.crossover_frequencies[3] = ME[5].clamp_f64(value) as f32, // crossover_freq_4
            6 => self.threshold_db = ME[6].clamp_f64(value) as f32, // threshold
            7 => self.ratio = ME[7].clamp_f64(value) as f32,       // ratio
            8 => self.attack_ms = ME[8].clamp_f64(value) as f32,   // attack
            9 => self.release_ms = ME[9].clamp_f64(value) as f32,  // release
            10 => self.range_db = ME[10].clamp_f64(value) as f32,  // range
            11 => self.knee_db = ME[11].clamp_f64(value) as f32,   // knee
            12 => self.hysteresis_db = ME[12].clamp_f64(value) as f32, // hysteresis
            13 => self.hold_ms = ME[13].clamp_f64(value) as f32,   // hold
            14 => self.mix = ME[14].clamp_f64(value) as f32,       // mix
            15 => self.link_channels = ME[15].clamp_f64(value) > 0.5, // link_channels
            16 => {
                // detection_mode
                self.detection_mode = if value as i32 == 1 {
                    "rms".to_string()
                } else {
                    "peak".to_string()
                };
            }
            17 => self.lookahead_ms = (value as f32).clamp(0.0, MAX_LOOKAHEAD_MS), // lookahead_ms
            _ => {}
        }
    }

    pub(super) fn rebuild_cached_parameters(&mut self) {
        if self.num_bands == 1 {
            self.cached_parameters = param_bridge::build_parameters(SINGLE_PARAMS, |index| {
                let bp = self.band_params.first();
                match index {
                    0 => Some(f64::from(self.threshold_db)),
                    1 => Some(f64::from(self.ratio)),
                    2 => Some(f64::from(self.attack_ms)),
                    3 => Some(f64::from(self.release_ms)),
                    4 => Some(f64::from(self.range_db)),
                    5 => Some(f64::from(self.knee_db)),
                    6 => Some(f64::from(self.hysteresis_db)),
                    7 => Some(f64::from(self.hold_ms)),
                    8 => Some(f64::from(self.mix)),
                    9 => Some(f64::from(u8::from(bp.is_some_and(|p| p.auto_makeup)))),
                    10 => Some(f64::from(u8::from(self.link_channels))),
                    11 => Some(f64::from(self.sidechain_hpf_hz)),
                    12 => Some(f64::from(self.lookahead_ms)),
                    13 => Some(f64::from(u8::from(self.detection_mode.eq_ignore_ascii_case("rms")))),
                    14 => Some(f64::from(u8::from(bp.is_some_and(|p| p.measured_auto_makeup)))),
                    _ => None,
                }
            });
            return;
        }
        let mut params = param_bridge::build_parameters(ME, |i| self.param_value(i));
        if let Some(num_bands) = params.iter_mut().find(|p| p.id.as_str() == "num_bands") {
            num_bands.update_mode = UpdateMode::Structural;
        }

        // processing_mode is not in GLOBAL_PARAMS, add manually
        let proc_mode_idx = i32::from(self.processing_mode == "spectral");
        params.push(
            Parameter::new_int("processing_mode", "Processing Mode", proc_mode_idx, 0, 1)
                .with_group("General")
                .with_update_mode(UpdateMode::Structural),
        );

        // Single-band aliases (not in GLOBAL_PARAMS, but needed for Expander PluginSettings)
        let bp0 = self.band_params.first();
        params.push(
            Parameter::new_bool(
                "auto_makeup",
                "Auto Makeup",
                bp0.is_some_and(|bp| bp.auto_makeup),
            )
            .with_group("Output"),
        );
        params.push(
            Parameter::new_bool(
                "measured_auto_makeup",
                "Measured Auto Makeup",
                bp0.is_some_and(|bp| bp.measured_auto_makeup),
            )
            .with_group("Output"),
        );
        params.push(
            Parameter::new_float(
                "sidechain_hpf_hz",
                "Sidechain HPF",
                self.sidechain_hpf_hz,
                0.0,
                500.0,
            )
            .with_group("Sidechain"),
        );

        // Per-band dynamics (not covered by GLOBAL_PARAMS)
        for i in 0..self.num_bands {
            let group = format!("Band {}", i + 1);
            let bp = &self.band_params[i];

            params.push(
                Parameter::new_float(
                    &format!("band_{i}_threshold"),
                    "Threshold",
                    bp.threshold_db.unwrap_or(self.threshold_db),
                    pk(MEB, "threshold").min_f64() as f32,
                    pk(MEB, "threshold").max_f64() as f32,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_float(
                    &format!("band_{i}_ratio"),
                    "Ratio",
                    bp.ratio.unwrap_or(self.ratio),
                    pk(MEB, "ratio").min_f64() as f32,
                    pk(MEB, "ratio").max_f64() as f32,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_float(
                    &format!("band_{i}_attack"),
                    "Attack",
                    bp.attack_ms.unwrap_or(self.attack_ms),
                    pk(MEB, "attack").min_f64() as f32,
                    pk(MEB, "attack").max_f64() as f32,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_float(
                    &format!("band_{i}_release"),
                    "Release",
                    bp.release_ms.unwrap_or(self.release_ms),
                    pk(MEB, "release").min_f64() as f32,
                    pk(MEB, "release").max_f64() as f32,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_float(
                    &format!("band_{i}_knee"),
                    "Knee",
                    bp.knee_db.unwrap_or(self.knee_db),
                    pk(MEB, "knee").min_f64() as f32,
                    pk(MEB, "knee").max_f64() as f32,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_float(
                    &format!("band_{i}_range"),
                    "Range",
                    bp.range_db.unwrap_or(self.range_db),
                    pk(MEB, "range").min_f64() as f32,
                    pk(MEB, "range").max_f64() as f32,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_float(
                    &format!("band_{i}_hysteresis"),
                    "Hysteresis",
                    bp.hysteresis_db.unwrap_or(self.hysteresis_db),
                    pk(MEB, "hysteresis").min_f64() as f32,
                    pk(MEB, "hysteresis").max_f64() as f32,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_float(
                    &format!("band_{i}_hold"),
                    "Hold",
                    bp.hold_ms.unwrap_or(self.hold_ms),
                    pk(MEB, "hold").min_f64() as f32,
                    pk(MEB, "hold").max_f64() as f32,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_bool(
                    &format!("band_{i}_auto_makeup"),
                    "Auto Makeup",
                    bp.auto_makeup,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_bool(
                    &format!("band_{i}_measured_auto_makeup"),
                    "Measured Auto Makeup",
                    bp.measured_auto_makeup,
                )
                .with_group(&group),
            );
            params.push(
                Parameter::new_bool(&format!("band_{i}_active"), "Active", bp.active)
                    .with_group(&group),
            );
            params.push(
                Parameter::new_bool(&format!("band_{i}_solo"), "Solo", bp.solo)
                    .with_group(&group),
            );
            params.push(
                Parameter::new_bool(&format!("band_{i}_bypass"), "Bypass", bp.bypass)
                    .with_group(&group),
            );
        }

        self.cached_parameters = params;
    }
    #[must_use]
    pub fn from_params(channels: usize, params: MultibandExpanderPluginParams) -> Self {
        Self::with_params(channels, params)
    }

    pub fn try_from_params<S: Into<f64>>(
        channels: usize,
        params: MultibandExpanderPluginParams,
        sample_rate: S,
    ) -> Result<Self, String> {
        let sample_rate = sample_rate.into();
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err("expander requires a positive finite sample rate".into());
        }
        if channels == 0 {
            return Err("expander requires at least one channel".into());
        }
        let max_bands = pk(ME, "num_bands").max_f64() as usize;
        if !(1..=max_bands).contains(&params.num_bands) {
            return Err(format!(
                "num_bands must be in 1..={max_bands}, got {}",
                params.num_bands
            ));
        }
        let finite = |name: &str, value: f32, min: f32, max: f32| {
            if value.is_finite() && (min..=max).contains(&value) {
                Ok(())
            } else {
                Err(format!(
                    "{name} must be finite and in {min}..={max}, got {value}"
                ))
            }
        };
        let finite_optional =
            |name: &str, value: Option<f32>, min: f32, max: f32| -> Result<(), String> {
                if let Some(value) = value {
                    finite(name, value, min, max)?;
                }
                Ok(())
            };
        finite("threshold", params.threshold_db, -80.0, 0.0)?;
        finite("ratio", params.ratio, 1.0, 20.0)?;
        finite("attack", params.attack_ms, 0.1, 50.0)?;
        finite("release", params.release_ms, 10.0, 2_000.0)?;
        finite("knee", params.knee_db, 0.0, 20.0)?;
        finite("range", params.range_db, 0.0, 80.0)?;
        finite("hysteresis", params.hysteresis_db, 0.0, 12.0)?;
        finite("hold", params.hold_ms, 0.0, 500.0)?;
        finite("mix", params.mix, 0.0, 1.0)?;
        finite("lookahead", params.lookahead_ms, 0.0, MAX_LOOKAHEAD_MS)?;
        finite(
            "sidechain_hpf_hz",
            params.sidechain_hpf_hz.unwrap_or(80.0),
            0.0,
            500.0,
        )?;
        for (index, band) in params.bands.iter().enumerate() {
            let prefix = |field: &str| format!("band_{index}_{field}");
            finite_optional(&prefix("threshold"), band.threshold_db, -80.0, 0.0)?;
            finite_optional(&prefix("ratio"), band.ratio, 1.0, 20.0)?;
            finite_optional(&prefix("attack"), band.attack_ms, 0.1, 50.0)?;
            finite_optional(&prefix("release"), band.release_ms, 10.0, 2_000.0)?;
            finite_optional(&prefix("knee"), band.knee_db, 0.0, 20.0)?;
            finite_optional(&prefix("range"), band.range_db, 0.0, 80.0)?;
            finite_optional(&prefix("hysteresis"), band.hysteresis_db, 0.0, 12.0)?;
            finite_optional(&prefix("hold"), band.hold_ms, 0.0, 500.0)?;
        }
        parse_detection_mode(&params.detection_mode)?;
        if !matches!(
            params.processing_mode.to_ascii_lowercase().as_str(),
            "time_domain" | "spectral"
        ) {
            return Err(format!(
                "unknown processing mode: {}",
                params.processing_mode
            ));
        }
        if params.processing_mode.eq_ignore_ascii_case("spectral") {
            let unsupported_makeup = params.auto_makeup.unwrap_or(false)
                || params.measured_auto_makeup.unwrap_or(false)
                || params
                    .bands
                    .iter()
                    .any(|band| band.auto_makeup || band.measured_auto_makeup);
            if !params.detection_mode.eq_ignore_ascii_case("peak")
                || !params.link_channels
                || params.lookahead_ms != 0.0
                || params.sidechain_hpf_hz.unwrap_or(0.0) != 0.0
                || unsupported_makeup
            {
                return Err("spectral mode supports Peak linked detection with zero lookahead/sidechain HPF and no auto makeup; rebuild in time_domain mode for those controls".into());
            }
        }
        let needed = params.num_bands.saturating_sub(1);
        let active = params.crossover_frequencies.iter().take(needed);
        let mut previous = 0.0;
        for (index, &frequency) in active.enumerate() {
            // No Nyquist bound: the crossover design clamps effectively.
            if !frequency.is_finite() || frequency <= previous {
                return Err(format!("invalid crossover frequency {index}: {frequency}"));
            }
            previous = frequency;
        }
        let mut plugin = Self::with_params(channels, params);
        plugin.initialize(sample_rate)?;
        Ok(plugin)
    }

    pub(super) fn build_crossovers(&mut self) {
        self.crossover_points.clear();
        self.allpass_compensators.clear();
        let num_xovers = self.num_bands.saturating_sub(1);
        for i in 0..num_xovers {
            let f = self.xover_smoothers[i].target();
            self.crossover_points.push(Lr4Crossover::new(
                f64::from(f),
                self.sample_rate,
                self.channels,
            ));
        }
        for b in 0..num_xovers {
            let mut comps = Vec::with_capacity(num_xovers.saturating_sub(b + 1));
            for j in (b + 1)..num_xovers {
                let f = self.xover_smoothers[j].target();
                comps.push(Lr4Crossover::new(
                    f64::from(f),
                    self.sample_rate,
                    self.channels,
                ));
            }
            self.allpass_compensators.push(comps);
        }
    }

    pub(super) fn update_coefficients(&mut self) {
        for (i, b) in self.band_expanders.iter_mut().enumerate() {
            let a = self
                .band_params
                .get(i)
                .and_then(|p| p.attack_ms)
                .unwrap_or(self.attack_ms);
            let r = self
                .band_params
                .get(i)
                .and_then(|p| p.release_ms)
                .unwrap_or(self.release_ms);
            b.attack_coeff = (-1.0 / (a * 0.001 * self.sample_rate as f32)).exp();
            b.release_coeff = (-1.0 / (r * 0.001 * self.sample_rate as f32)).exp();
        }

        // Also update spectral-mode coefficients if active
        if let Some(ss) = &mut self.spectral {
            ss.update_band_coefficients(
                self.num_bands,
                &self.band_params,
                self.attack_ms,
                self.release_ms,
                self.sample_rate,
            );
        }
    }

    pub(super) fn update_lookahead_delay(&mut self) {
        for band_bufs in &mut self.lookahead_buffers {
            for buf in band_bufs {
                buf.set_delay_ms(self.lookahead_ms, self.sample_rate);
            }
        }
        // Keep the dry-path delay in sync with the wet-path lookahead.
        for buf in &mut self.dry_lookahead_buffers {
            buf.set_delay_ms(self.lookahead_ms, self.sample_rate);
        }
    }

    fn opening_threshold(threshold: f32, knee: f32) -> f32 {
        // The centered soft knee reaches unity at its upper edge. Keep hold
        // and hysteresis referenced to that edge, not the nonzero center gain.
        if knee < 0.1 {
            threshold
        } else {
            threshold + knee / 2.0
        }
    }

    pub(super) fn calculate_expansion_attenuation(
        idb: f32,
        th: f32,
        ratio: f32,
        knee: f32,
        range: f32,
    ) -> f32 {
        // A 1 dB input decrease below threshold produces ratio dB at output.
        let slope = ratio.max(1.0) - 1.0;
        let atten = if knee < 0.1 {
            if idb >= th { 0.0 } else { (th - idb) * slope }
        } else if idb > th + knee / 2.0 {
            0.0
        } else if idb < th - knee / 2.0 {
            (th - idb) * slope
        } else {
            let b = th + knee / 2.0 - idb;
            let kf = b / knee;
            kf * kf * (knee / 2.0) * slope
        };
        atten.min(range)
    }

    /// Process one STFT hop for the spectral mode.
    ///
    /// Called after `fft_size` samples have been accumulated in the input ring.
    /// Applies per-bin expansion envelope then IFFT + OLA.
    ///
    /// # Expansion model
    /// Each bin's magnitude (in dB) acts as the "input level" to the expander.
    /// The bin is assigned to a band via `bin_to_band`; the band supplies
    /// threshold / ratio / knee / range / hold / hysteresis parameters.
    /// Attack/release coefficients are at *hop rate* so time constants are
    /// perceptually equivalent to the time-domain mode.
    pub(super) fn process_spectral_hop(&mut self, any_solo: bool) {
        let Some(ss) = &mut self.spectral else { return };

        let fft_size = ss.fft_size;
        let num_bins = ss.num_bins;
        let scale = ss.output_scale;
        let mask = ss.output_accumulator_mask;
        // Window sum used for correct magnitude normalization (see mag computation below).
        let window_sum: f32 = ss.analysis_window.iter().sum();
        let channels = self.channels;

        // Snapshot band parameters in pre-allocated STFT state to avoid
        // borrowing conflicts without allocating on every audio hop.
        let hop_rate = self.sample_rate as f32 / ss.hop_size as f32;
        debug_assert!(ss.band_info.len() >= self.num_bands);
        for (b, band_info) in ss.band_info.iter_mut().enumerate().take(self.num_bands) {
            let bp = self.band_params.get(b);
            let hold_ms = bp.and_then(|p| p.hold_ms).unwrap_or(self.hold_ms);
            *band_info = SpectralBandInfo {
                threshold_db: bp.and_then(|p| p.threshold_db).unwrap_or(self.threshold_db),
                ratio: bp.and_then(|p| p.ratio).unwrap_or(self.ratio),
                knee_db: bp.and_then(|p| p.knee_db).unwrap_or(self.knee_db),
                range_db: bp.and_then(|p| p.range_db).unwrap_or(self.range_db),
                hysteresis_db: bp
                    .and_then(|p| p.hysteresis_db)
                    .unwrap_or(self.hysteresis_db),
                hold_hops: (hold_ms * 0.001 * hop_rate).round() as usize,
                bypass: bp.is_some_and(|p| p.bypass),
                active: bp.is_none_or(|p| p.active),
                solo: bp.is_some_and(|p| p.solo),
            };
        }

        // Spectral mode requires linked detection. Collect every channel's
        // spectrum before applying gain so channel order cannot change the link.
        ss.linked_bin_norms.fill(0.0);
        for ch in 0..channels {
            // --- Forward FFT ---
            // Apply Hann window to the linear input buffer
            for i in 0..fft_size {
                ss.windowed_buf[i] = ss.input_buffers[ch][i] * ss.analysis_window[i];
            }
            // forward() reads time_buffer, writes freq_buffer
            ss.fft_processors[ch]
                .time_buffer
                .copy_from_slice(&ss.windowed_buf);
            ss.fft_processors[ch].forward();
            for k in 0..num_bins {
                ss.linked_bin_norms[k] =
                    ss.linked_bin_norms[k].max(ss.fft_processors[ch].freq_buffer[k].norm());
            }
        }

        #[cfg(feature = "qa")]
        if let Some(denoising) = &mut self.denoising {
            denoising.prepare(&ss.linked_bin_norms, window_sum, self.sample_rate);
        }

        for ch in 0..channels {
            ss.freq_scratch
                .copy_from_slice(&ss.fft_processors[ch].freq_buffer);

            // --- Per-bin expansion ---
            for k in 0..num_bins {
                let b = ss.bin_to_band[k];
                let info = &ss.band_info[b];
                #[cfg(feature = "qa")]
                {
                    ss.synthesis_gains[ch * num_bins + k] = 1.0;
                }

                // Muted bands (solo active, this band not solo)
                if any_solo && !info.solo {
                    ss.freq_scratch[k] = Complex::new(0.0, 0.0);
                    #[cfg(feature = "qa")]
                    {
                        ss.synthesis_gains[ch * num_bins + k] = 0.0;
                    }
                    continue;
                }

                // Bypassed or inactive bands: no gain change
                if info.bypass || !info.active {
                    continue;
                }

                // Bin magnitude normalized to equivalent time-domain amplitude.
                //
                // The realfft forward transform is unnormalized: a cosine with
                // amplitude A at a bin center and a Hann window of sum W gives
                // |X[k]| = A * W / 2 (for a one-sided positive-frequency bin).
                // Multiplying by 2/W recovers amplitude A, making the threshold
                // (in dBFS) numerically consistent with the time-domain mode.
                // For a standard Hann window, W = fft_size / 2.
                let mag = ss.linked_bin_norms[k] * (2.0 / window_sum);
                let mag_db = 20.0 * fast_log10(mag.max(1e-10));

                // Update gate state and envelope (at hop rate)
                let state = &mut ss.bin_states[ch][k];
                let th = info.threshold_db;
                let opening = Self::opening_threshold(th, info.knee_db);
                let hys = info.hysteresis_db;

                let target_atten = match state.gate_state {
                    GateState::Open => {
                        if mag_db < opening {
                            state.gate_state = GateState::Hold;
                            state.hold_counter = info.hold_hops;
                            0.0
                        } else {
                            0.0
                        }
                    }
                    GateState::Hold => {
                        if mag_db >= opening {
                            state.gate_state = GateState::Open;
                            0.0
                        } else if state.hold_counter > 0 {
                            state.hold_counter -= 1;
                            0.0
                        } else if mag_db < opening - hys {
                            state.gate_state = GateState::Closing;
                            Self::calculate_expansion_attenuation(
                                mag_db,
                                th,
                                info.ratio,
                                info.knee_db,
                                info.range_db,
                            )
                        } else {
                            0.0
                        }
                    }
                    GateState::Closing => {
                        if mag_db >= opening {
                            state.gate_state = GateState::Open;
                            0.0
                        } else {
                            Self::calculate_expansion_attenuation(
                                mag_db,
                                th,
                                info.ratio,
                                info.knee_db,
                                info.range_db,
                            )
                        }
                    }
                };

                // One-pole envelope smoothing at hop rate:
                // target_atten > envelope_db => attenuation increasing (closing -> release)
                // target_atten <= envelope_db => attenuation decreasing (opening -> attack)
                let coeff = if target_atten > state.envelope_db {
                    ss.band_release_hop[b]
                } else {
                    ss.band_attack_hop[b]
                };
                state.envelope_db = target_atten + coeff * (state.envelope_db - target_atten);

                // Apply gain to the complex bin
                let gain = fast_pow10(-state.envelope_db / 20.0);
                #[cfg(feature = "qa")]
                let gain = self
                    .denoising
                    .as_ref()
                    .map_or(gain, |mode| mode.gain(k, gain));
                #[cfg(feature = "qa")]
                {
                    ss.synthesis_gains[ch * num_bins + k] = gain;
                }
                ss.freq_scratch[k] *= gain;
            }

            // --- Inverse FFT ---
            ss.fft_processors[ch]
                .freq_buffer
                .copy_from_slice(&ss.freq_scratch);
            ss.fft_processors[ch].inverse();

            // Apply synthesis window (Hann) + scale, overlap-add into ring
            let next_pos = ss.next_add_position;
            // Never wrap negative-time synthesis into a later ring revolution.
            for i in ss.synthesis_discard..fft_size {
                let frame_idx = (next_pos + i) & mask;
                let s = ss.fft_processors[ch].time_buffer[i]
                    * ss.analysis_window[i]  // synthesis window = same Hann
                    * scale;
                ss.output_accumulator[frame_idx * channels + ch] += s;
            }
        }

        // Advance OLA write position by one hop
        #[cfg(feature = "qa")]
        {
            ss.rendered_hops += 1;
        }
        ss.next_add_position = (ss.next_add_position + ss.hop_size) & mask;

        // Zero the "fresh" fft_size positions just past the write head.
        // Each IFFT produces fft_size samples; we must clear the full fft_size
        // region that the next write will occupy, not just hop_size, otherwise
        // stale samples from earlier cycles contaminate the overlap-add sum.
        {
            let clear_start = (ss.next_add_position + fft_size) & mask;
            for i in 0..fft_size {
                let frame_idx = (clear_start + i) & mask;
                for ch in 0..channels {
                    ss.output_accumulator[frame_idx * channels + ch] = 0.0;
                }
            }
        }

        if ss.synthesis_discard > 0 {
            ss.synthesis_discard -= ss.hop_size;
        } else {
            // Preceding windows contribute without publishing incomplete output.
            ss.output_accumulator_fill += ss.hop_size;
        }
    }

    /// Main in-place processing entry point for spectral mode.
    ///
    /// Feeds interleaved samples into per-channel ring buffers. Each time
    /// `fft_size` samples have accumulated (after the initial fill), a STFT
    /// frame is processed. The OLA output is drained into the caller's buffer.
    pub(super) fn process_spectral_in_place(
        &mut self,
        buffer: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<usize> {
        enable_ftz_daz();
        let nf = context.num_frames;
        let channels = self.channels;

        let any_solo =
            (0..self.num_bands).any(|b| self.band_params.get(b).is_some_and(|p| p.solo));

        if self.dry_buffer.len() < buffer.len() {
            return Err("spectral expander block exceeds preallocated capacity".into());
        }
        self.dry_buffer[..buffer.len()].copy_from_slice(buffer);

        // Zero the output portion of the buffer — we'll drain OLA into it
        buffer[..nf * channels].fill(0.0);

        let mut input_pos = 0; // frame index into the caller's buffer
        let mut output_pos = 0; // frame index into the caller's output

        // Spectral state must be Some in this mode. A processing_mode/spectral
        // desync is a structural error surfaced as Err, never a realtime panic.
        let (fft_size, hop_size) = match self.spectral.as_ref() {
            Some(ss) => (ss.fft_size, ss.hop_size),
            None => return Err("spectral expander state missing for spectral mode".into()),
        };

        // Startup padding or queued OLA output can fill this callback before
        // its entire input is staged. Always consume that remaining input;
        // newly generated output stays in the existing accumulator for later.
        while input_pos < nf || output_pos < nf {
            // --- Step 1: Fill input ring from caller's buffer ---
            if input_pos < nf {
                let ss = self.spectral.as_mut().ok_or_else(|| {
                    "spectral expander state missing for spectral mode".to_string()
                })?;
                let overlap = fft_size - hop_size;
                let space_in_tail = fft_size - ss.input_fill;
                let available = nf - input_pos;
                let to_copy = space_in_tail.min(available);

                if to_copy > 0 {
                    for ch in 0..channels {
                        for i in 0..to_copy {
                            ss.input_buffers[ch][ss.input_fill + i] =
                                self.dry_buffer[(input_pos + i) * channels + ch];
                        }
                    }
                    ss.input_fill += to_copy;
                    input_pos += to_copy;
                    let _ = overlap; // suppress unused warning
                }
            }

            // --- Step 2: Process STFT frames while we have a full window ---
            {
                let (input_fill, hop) = match self.spectral.as_ref() {
                    Some(ss) => (ss.input_fill, ss.hop_size),
                    None => return Err("spectral expander state missing for spectral mode".into()),
                };
                if input_fill >= fft_size {
                    self.process_spectral_hop(any_solo);
                    // Shift input ring: keep overlap = fft_size - hop_size samples
                    let ss = self.spectral.as_mut().ok_or_else(|| {
                        "spectral expander state missing for spectral mode".to_string()
                    })?;
                    let overlap = fft_size - hop;
                    for buffer in ss.input_buffers.iter_mut().take(channels) {
                        buffer.copy_within(hop..fft_size, 0);
                        buffer[overlap..].fill(0.0);
                    }
                    ss.input_fill = overlap;
                }
            }

            // --- Step 3: Drain available OLA frames into output ---
            {
                let ss = self.spectral.as_mut().ok_or_else(|| {
                    "spectral expander state missing for spectral mode".to_string()
                })?;
                if ss.startup_padding_remaining > 0 && output_pos < nf {
                    let frames_to_pad = ss.startup_padding_remaining.min(nf - output_pos);
                    ss.startup_padding_remaining -= frames_to_pad;
                    output_pos += frames_to_pad;
                }
                let frames_to_drain = ss.output_accumulator_fill.min(nf - output_pos);
                if frames_to_drain > 0 {
                    let mask = ss.output_accumulator_mask;
                    for i in 0..frames_to_drain {
                        let read_idx = (ss.output_read_position + i) & mask;
                        let out_base = (output_pos + i) * channels;
                        for ch in 0..channels {
                            buffer[out_base + ch] +=
                                ss.output_accumulator[read_idx * channels + ch];
                        }
                    }
                    // Clear drained frames
                    for i in 0..frames_to_drain {
                        let read_idx = (ss.output_read_position + i) & mask;
                        for ch in 0..channels {
                            ss.output_accumulator[read_idx * channels + ch] = 0.0;
                        }
                    }
                    ss.output_read_position = (ss.output_read_position + frames_to_drain) & mask;
                    ss.output_accumulator_fill -= frames_to_drain;
                    output_pos += frames_to_drain;
                } else if input_pos >= nf {
                    // No output ready: output silence for this iteration and break
                    // This happens only during initial latency fill
                    output_pos = nf;
                }
            }
        }

        // Apply wet/dry mix with latency-compensated dry signal.
        // The causal STFT schedule introduces fft_size samples of latency.
        // We delay the dry path by the same amount so dry and wet stay time-aligned,
        // preventing comb-filter notches when mix < 1.0.
        {
            let ss = self
                .spectral
                .as_mut()
                .ok_or_else(|| "spectral expander state missing for spectral mode".to_string())?;
            for i in 0..nf {
                let g_mix = self.mix_smoother.advance();
                for ch in 0..channels {
                    let idx = i * channels + ch;
                    // Push the raw dry sample; read back the delayed copy.
                    let dry_pos = ss.dry_delay_pos + ch;
                    let delayed_dry = ss.dry_delay_buf[dry_pos];
                    ss.dry_delay_buf[dry_pos] = self.dry_buffer[idx];
                    buffer[idx] = delayed_dry * (1.0 - g_mix) + buffer[idx] * g_mix;
                }
                // Advance the dry delay cursor by one frame (channels floats).
                ss.dry_delay_pos += channels;
                if ss.dry_delay_pos >= ss.dry_delay_len {
                    ss.dry_delay_pos = 0;
                }
            }
        }

        self.cache_update_counter = self.cache_update_counter.saturating_add(nf);
        let cache_interval = (self.sample_rate as usize / 30).max(1);
        if self.cache_update_counter >= cache_interval {
            self.cache_update_counter %= cache_interval;
            self.band_levels_db.fill(-120.0);
            self.attenuation_flattened.fill(0.0);
            self.is_open_buffer.fill(false);
            if let Some(ss) = &self.spectral {
                for ch in 0..channels {
                    for bin in 0..ss.num_bins {
                        let band = ss.bin_to_band[bin];
                        let state = &ss.bin_states[ch][bin];
                        self.attenuation_flattened[band * channels + ch] =
                            self.attenuation_flattened[band * channels + ch].max(state.envelope_db);
                        self.is_open_buffer[band] |= state.gate_state != GateState::Closing;
                    }
                }
            }
            for band in 0..self.num_bands {
                let attenuation = self.attenuation_flattened
                    [band * channels..(band + 1) * channels]
                    .iter()
                    .copied()
                    .fold(0.0_f32, f32::max);
                self.band_levels_db[band] = self.threshold_db - attenuation;
            }
            self.cache.update(|data| {
                data.update(
                    &self.attenuation_flattened,
                    &self.is_open_buffer,
                    &self.band_levels_db,
                    &self.crossover_frequencies,
                );
            });
        }

        flush_denormals_inplace(buffer);
        Ok(nf)
    }
}

impl MultibandExpanderPlugin {
    /// Backward-compatible parameter list accessor.
    #[must_use]
    pub fn parameters(&self) -> Vec<Parameter> {
        self.cached_parameters.clone()
    }

    pub fn set_parameter(&mut self, id: ParameterId, value: ParameterValue) -> PluginResult<()> {
        if self.drain_remaining.is_some() {
            return if self.get_parameter(&id).as_ref() == Some(&value) {
                Ok(())
            } else {
                Err("reset the multiband expander before changing controls after drain".into())
            };
        }
        // Handle processing_mode separately (not in GLOBAL_PARAMS)
        if id.as_str() == "processing_mode" {
            value
                .as_int()
                .ok_or_else(|| "processing_mode must be an integer".to_string())?;
            return Err(
                "processing_mode is structural; rebuild the plugin off the audio thread".into(),
            );
        }
        if id.as_str() == "num_bands" {
            return Err("num_bands is structural; rebuild the plugin off the audio thread".into());
        }
        if id.as_str() == "sidechain_hpf_hz" {
            let v = value
                .as_float()
                .ok_or_else(|| "sidechain_hpf_hz must be a float".to_string())?;
            if !v.is_finite() || !(0.0..=500.0).contains(&v) {
                return Err("sidechain_hpf_hz must be finite and in 0..=500".into());
            }
            self.sidechain_hpf_hz = v;
            return Ok(());
        }

        // Try global params via param_bridge
        if !id.as_str().starts_with("band_")
            && let Ok(idx) =
                param_bridge::set_parameter(ME, &id, &value, |i, v| self.set_param_value(i, v))
        {
            // Side effects for specific global params
            match idx {
                0 => {
                    // num_bands changed
                    let nb = self.num_bands;
                    self.build_crossovers();
                    while self.band_params.len() < nb {
                        self.band_params.push(BandExpanderParams::default());
                    }
                    while self.band_expanders.len() < nb {
                        self.band_expanders.push(BandExpander {
                            envelope: vec![0.0; self.channels],
                            peak_env: vec![0.0; self.channels],
                            gate_state: vec![GateState::Open; self.channels],
                            hold_counter: vec![0; self.channels],
                            attack_coeff: 0.0,
                            release_coeff: 0.0,
                        });
                    }
                    while self.lookahead_buffers.len() < nb {
                        self.lookahead_buffers.push(
                            (0..self.channels)
                                .map(|_| {
                                    LookaheadBuffer::from_ms(MAX_LOOKAHEAD_MS, self.sample_rate, 1)
                                })
                                .collect(),
                        );
                    }
                    self.update_lookahead_delay();
                    while self.measured_makeups.len() < nb {
                        self.measured_makeups
                            .push(MeasuredMakeup::new(1000.0, self.sample_rate));
                    }
                    let det_mode = parse_detection_mode(&self.detection_mode)?;
                    while self.level_detectors.len() < nb {
                        self.level_detectors.push(
                            (0..self.channels)
                                .map(|_| LevelDetector::new(det_mode, self.sample_rate))
                                .collect(),
                        );
                    }
                    self.band_levels_db.resize(nb, -100.0);
                    self.attenuation_flattened.resize(nb * self.channels, 0.0);
                    self.is_open_buffer.resize(nb, false);
                    self.update_coefficients();

                    // Rebuild spectral bin->band mapping
                    if let Some(ss) = &mut self.spectral {
                        ss.update_bin_to_band(self.sample_rate, &self.crossover_frequencies, nb);
                        ss.band_info.resize(nb, SpectralBandInfo::default());
                        ss.update_band_coefficients(
                            nb,
                            &self.band_params,
                            self.attack_ms,
                            self.release_ms,
                            self.sample_rate,
                        );
                        for ch_states in &mut ss.bin_states {
                            ch_states.resize_with(ss.num_bins, SpectralBinState::new);
                        }
                    }
                }
                2..=5 => {
                    // crossover_freq_1..4 changed
                    let xover_idx = idx - 2;
                    if xover_idx < self.xover_smoothers.len() {
                        self.xover_smoothers[xover_idx]
                            .set_target(self.crossover_frequencies[xover_idx]);
                    }
                    // Update spectral bin->band mapping
                    if let Some(ss) = &mut self.spectral {
                        ss.update_bin_to_band(
                            self.sample_rate,
                            &self.crossover_frequencies,
                            self.num_bands,
                        );
                    }
                }
                6 => {
                    // threshold changed
                    self.threshold_smoother.set_target(self.threshold_db);
                }
                8 | 9 => {
                    // attack or release changed
                    self.update_coefficients();
                }
                14 => {
                    // mix changed
                    self.mix_smoother.set_target(self.mix);
                }
                16 => {
                    // detection_mode changed
                    let det_mode = parse_detection_mode(&self.detection_mode)?;
                    for band_dets in &mut self.level_detectors {
                        for det in band_dets {
                            det.set_mode(det_mode);
                        }
                    }
                }
                17 => {
                    // lookahead_ms changed
                    self.update_lookahead_delay();
                }
                _ => {}
            }
            return Ok(());
        }

        // Single-band aliases: map unprefixed names to band_params[0]
        let name = id.as_str();
        match name {
            "auto_makeup" => {
                let v = value
                    .as_bool()
                    .ok_or_else(|| "auto_makeup must be a boolean".to_string())?;
                if let Some(bp) = self.band_params.first_mut() {
                    bp.auto_makeup = v;
                }
                return Ok(());
            }
            "measured_auto_makeup" => {
                let v = value
                    .as_bool()
                    .ok_or_else(|| "measured_auto_makeup must be a boolean".to_string())?;
                if let Some(bp) = self.band_params.first_mut() {
                    bp.measured_auto_makeup = v;
                }
                return Ok(());
            }
            "sidechain_hpf_hz" => {
                let v = value
                    .as_float()
                    .ok_or_else(|| "sidechain_hpf_hz must be a float".to_string())?;
                if !v.is_finite() || !(0.0..=500.0).contains(&v) {
                    return Err("sidechain_hpf_hz must be finite and in 0..=500".into());
                }
                self.sidechain_hpf_hz = v;
                return Ok(());
            }
            _ => {}
        }

        // Fall through to band-level param handling
        if name.starts_with("band_") {
            let mut parts = name.split('_');
            let _band = parts.next();
            if let (Some(index), Some(field)) = (parts.next(), parts.next()) {
                let b_idx = index
                    .parse::<usize>()
                    .map_err(|e| format!("Invalid band index: {e}"))?;
                if b_idx < self.num_bands {
                    let bp = &mut self.band_params[b_idx];
                    match field {
                        "threshold" => {
                            let v = value
                                .as_float()
                                .ok_or_else(|| format!("{name} must be a float"))?;
                            if v.is_finite() {
                                bp.threshold_db = Some(v);
                            }
                        }
                        "ratio" => {
                            let v = value
                                .as_float()
                                .ok_or_else(|| format!("{name} must be a float"))?;
                            if v.is_finite() {
                                bp.ratio = Some(v);
                            }
                        }
                        "attack" => {
                            let v = value
                                .as_float()
                                .ok_or_else(|| format!("{name} must be a float"))?;
                            if v.is_finite() {
                                bp.attack_ms = Some(v);
                                self.update_coefficients();
                            }
                        }
                        "release" => {
                            let v = value
                                .as_float()
                                .ok_or_else(|| format!("{name} must be a float"))?;
                            if v.is_finite() {
                                bp.release_ms = Some(v);
                                self.update_coefficients();
                            }
                        }
                        "knee" => {
                            let v = value
                                .as_float()
                                .ok_or_else(|| format!("{name} must be a float"))?;
                            if v.is_finite() {
                                bp.knee_db = Some(v);
                            }
                        }
                        "range" => {
                            let v = value
                                .as_float()
                                .ok_or_else(|| format!("{name} must be a float"))?;
                            if v.is_finite() {
                                bp.range_db = Some(v);
                            }
                        }
                        "hysteresis" => {
                            let v = value
                                .as_float()
                                .ok_or_else(|| format!("{name} must be a float"))?;
                            if v.is_finite() {
                                bp.hysteresis_db = Some(v);
                            }
                        }
                        "hold" => {
                            let v = value
                                .as_float()
                                .ok_or_else(|| format!("{name} must be a float"))?;
                            if v.is_finite() {
                                bp.hold_ms = Some(v);
                            }
                        }
                        "auto" => {
                            bp.auto_makeup = value
                                .as_bool()
                                .ok_or_else(|| format!("{name} must be a boolean"))?;
                        }
                        "measured" => {
                            bp.measured_auto_makeup = value
                                .as_bool()
                                .ok_or_else(|| format!("{name} must be a boolean"))?;
                        }
                        "active" => {
                            bp.active = value
                                .as_bool()
                                .ok_or_else(|| format!("{name} must be a boolean"))?;
                        }
                        "solo" => {
                            bp.solo = value
                                .as_bool()
                                .ok_or_else(|| format!("{name} must be a boolean"))?;
                        }
                        "bypass" => {
                            bp.bypass = value
                                .as_bool()
                                .ok_or_else(|| format!("{name} must be a boolean"))?;
                        }
                        _ => return Err(format!("Unknown band field: {field}")),
                    }
                } else {
                    return Err(format!("Band index {b_idx} out of range"));
                }
            }
        } else {
            return Err(format!("Unknown parameter: {id}"));
        }
        Ok(())
    }

    #[must_use]
    pub fn get_parameter(&self, id: &ParameterId) -> Option<ParameterValue> {
        // Handle processing_mode separately (not in GLOBAL_PARAMS)
        if id.as_str() == "processing_mode" {
            let idx = i32::from(self.processing_mode == "spectral");
            return Some(ParameterValue::Int(idx));
        }
        // Try global params first
        if let Some(v) = param_bridge::get_parameter(ME, id, |i| self.param_value(i)) {
            return Some(v);
        }
        // Single-band aliases: map unprefixed names to band_params[0]
        let name = id.as_str();
        match name {
            "auto_makeup" => {
                return Some(ParameterValue::Bool(
                    self.band_params.first().is_some_and(|bp| bp.auto_makeup),
                ));
            }
            "measured_auto_makeup" => {
                return Some(ParameterValue::Bool(
                    self.band_params
                        .first()
                        .is_some_and(|bp| bp.measured_auto_makeup),
                ));
            }
            "sidechain_hpf_hz" => {
                return Some(ParameterValue::Float(self.sidechain_hpf_hz));
            }
            _ => {}
        }
        // Fall through to band-level params
        let name = id.as_str();
        if name.starts_with("band_") {
            let mut parts = name.split('_');
            let _band = parts.next();
            if let (Some(index), Some(field)) = (parts.next(), parts.next()) {
                let b_idx = index.parse::<usize>().unwrap_or(0);
                if b_idx < self.num_bands {
                    let bp = &self.band_params[b_idx];
                    match field {
                        "threshold" => Some(ParameterValue::Float(
                            bp.threshold_db.unwrap_or(self.threshold_db),
                        )),
                        "ratio" => Some(ParameterValue::Float(bp.ratio.unwrap_or(self.ratio))),
                        "attack" => Some(ParameterValue::Float(
                            bp.attack_ms.unwrap_or(self.attack_ms),
                        )),
                        "release" => Some(ParameterValue::Float(
                            bp.release_ms.unwrap_or(self.release_ms),
                        )),
                        "knee" => Some(ParameterValue::Float(bp.knee_db.unwrap_or(self.knee_db))),
                        "range" => {
                            Some(ParameterValue::Float(bp.range_db.unwrap_or(self.range_db)))
                        }
                        "hysteresis" => Some(ParameterValue::Float(
                            bp.hysteresis_db.unwrap_or(self.hysteresis_db),
                        )),
                        "hold" => Some(ParameterValue::Float(bp.hold_ms.unwrap_or(self.hold_ms))),
                        "auto" => Some(ParameterValue::Bool(bp.auto_makeup)),
                        "measured" => Some(ParameterValue::Bool(bp.measured_auto_makeup)),
                        "active" => Some(ParameterValue::Bool(bp.active)),
                        "solo" => Some(ParameterValue::Bool(bp.solo)),
                        "bypass" => Some(ParameterValue::Bool(bp.bypass)),
                        _ => None,
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    }
}

impl MultibandExpanderPlugin {
    /// Exact audio support when no recursive wet path can contribute.
    fn finite_response_frames(&self) -> Option<usize> {
        if !self.initialized {
            return None;
        }
        let settled_dry = self.mix_smoother.current() == 0.0 && self.mix_smoother.target() == 0.0;
        let broadband = self.num_bands == 1 && self.processing_mode == "time_domain";
        if settled_dry || broadband {
            Some(self.latency_samples())
        } else {
            self.spectral.as_ref().map(|ss| {
                let phase = ss.input_fill - (ss.fft_size - ss.hop_size);
                // Last source-containing origin floor((T-1)/H)*H contributes
                // through exclusive emitted time 2N+origin, including N delay.
                2 * ss.fft_size - ss.hop_size + (ss.hop_size - phase) % ss.hop_size
            })
        }
    }

    fn drain_spectral(
        &mut self,
        output: &mut [f32],
        context: &ProcessContext,
        remaining: usize,
    ) -> PluginResult<PluginDrainResult> {
        let ss = self.spectral.as_mut().expect("prepared spectral state");
        if ss.drain_read == ss.drain_frames {
            let frames = remaining.min(ss.hop_size);
            let samples = frames * self.channels;
            let mut cache = std::mem::take(&mut ss.drain_cache);
            cache[..samples].fill(0.0);
            let mut drain_context = *context;
            drain_context.num_frames = frames;
            // Detector/gain histories continue normally. They multiply finite
            // windowed audio and do not create an additional recursive tail.
            #[cfg(feature = "qa")]
            if let Some(mode) = &mut self.denoising {
                mode.set_draining(true);
            }
            let result = self.process_stream(&mut cache[..samples], &drain_context);
            #[cfg(feature = "qa")]
            if let Some(mode) = &mut self.denoising {
                mode.set_draining(false);
            }
            let ss = self
                .spectral
                .as_mut()
                .expect("spectral mode remains prepared");
            ss.drain_cache = cache;
            result?;
            ss.drain_frames = frames;
            ss.drain_read = 0;
            // Tail metadata describes the accepted EOS epoch, not a countdown
            // that can shrink when this refill finishes an in-flight dry fade.
            ss.drain_full_support |= remaining > ss.fft_size;
        }
        let ss = self.spectral.as_mut().expect("prepared spectral state");
        let frames = (output.len() / self.channels).min(ss.drain_frames - ss.drain_read);
        let start = ss.drain_read * self.channels;
        output[..frames * self.channels]
            .copy_from_slice(&ss.drain_cache[start..start + frames * self.channels]);
        ss.drain_read += frames;
        self.drain_remaining = Some(remaining - frames);
        Ok(PluginDrainResult {
            frames,
            complete: remaining == frames,
        })
    }

    fn process_stream(
        &mut self,
        buffer: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<usize> {
        let nf = context.num_frames;
        let expected_len = nf
            .checked_mul(self.channels)
            .ok_or_else(|| "expander buffer length overflow".to_string())?;
        if self.channels == 0 {
            return Err("expander requires at least one channel".into());
        }
        if buffer.len() != expected_len {
            return Err(format!(
                "expander expected {expected_len} samples, got {}",
                buffer.len()
            ));
        }
        for sample in buffer.iter_mut() {
            if !sample.is_finite() {
                *sample = 0.0;
            }
        }
        if nf > MAX_BLOCK_FRAMES {
            let mut processed = 0;
            while processed < nf {
                let chunk_frames = (nf - processed).min(MAX_BLOCK_FRAMES);
                let sample_start = processed * self.channels;
                let sample_end = sample_start + chunk_frames * self.channels;
                let chunk_ctx = ProcessContext::new(context.sample_rate, chunk_frames);
                self.process_stream(&mut buffer[sample_start..sample_end], &chunk_ctx)?;
                processed += chunk_frames;
            }
            return Ok(nf);
        }
        // Dispatch after chunking so spectral processing never grows scratch buffers.
        if self.processing_mode == "spectral" {
            return self.process_spectral_in_place(buffer, context);
        }

        enable_ftz_daz();
        let stride = nf * self.channels;
        debug_assert!(self.dry_buffer.len() >= buffer.len());
        debug_assert!(self.band_buffers.len() >= self.num_bands * stride);

        self.dry_buffer[..buffer.len()].copy_from_slice(buffer);

        // Advance crossovers per sample so automation is callback-partition invariant.
        for frame in 0..nf {
            for i in 0..self.num_bands.saturating_sub(1) {
                let frequency = f64::from(self.xover_smoothers[i].advance());
                self.crossover_points[i].set_frequency(frequency);
                for b in 0..i {
                    self.allpass_compensators[b][i - b - 1].set_frequency(frequency);
                }
            }
            for ch in 0..self.channels {
                let idx = frame * self.channels + ch;
                let mut rem = f64::from(buffer[idx]);
                for xidx in 0..(self.num_bands - 1) {
                    let (mut low, high) = self.crossover_points[xidx].process(rem, ch);
                    for comp in &mut self.allpass_compensators[xidx] {
                        let (al, ah) = comp.process(low, ch);
                        low = al + ah;
                    }
                    self.band_buffers[xidx * stride + idx] = low as f32;
                    rem = high;
                }
                self.band_buffers[(self.num_bands - 1) * stride + idx] = rem as f32;
            }
        }

        for values in &mut self.automation_values[..nf] {
            values[0] = self.threshold_smoother.advance();
            values[1] = self.mix_smoother.advance();
        }

        let mut any_solo = false;
        for b in 0..self.num_bands {
            if let Some(p) = self.band_params.get(b)
                && p.solo
            {
                any_solo = true;
                break;
            }
        }

        let use_lookahead = self.lookahead_ms > 0.0;

        // 3. Dynamic Processing per Band
        for b in 0..self.num_bands {
            let bp = self.band_params.get(b);
            let is_bypassed = bp.is_some_and(|p| p.bypass);
            let is_passive = !bp.is_none_or(|p| p.active);
            let is_muted = any_solo && !bp.is_some_and(|p| p.solo);

            if is_muted {
                let off = b * stride;
                self.band_buffers[off..off + stride].fill(0.0);
                self.band_levels_db[b] = -100.0;
                continue;
            }

            if is_bypassed || is_passive {
                // Bypass skips gain computation, not common lookahead latency.
                let off = b * stride;
                let mut max_abs = 0.0f32;
                for frame in 0..nf {
                    for ch in 0..self.channels {
                        let idx = off + frame * self.channels + ch;
                        max_abs = max_abs.max(self.band_buffers[idx].abs());
                        if use_lookahead {
                            self.band_buffers[idx] =
                                self.lookahead_buffers[b][ch].push(self.band_buffers[idx]);
                        }
                    }
                }
                self.band_levels_db[b] = 20.0 * fast_log10(max_abs.max(1e-10));
                continue;
            }

            let threshold_override = bp.and_then(|p| p.threshold_db);
            let rat = bp.and_then(|p| p.ratio).unwrap_or(self.ratio);
            let kn = bp.and_then(|p| p.knee_db).unwrap_or(self.knee_db);
            let rg = bp.and_then(|p| p.range_db).unwrap_or(self.range_db);
            let hys = bp
                .and_then(|p| p.hysteresis_db)
                .unwrap_or(self.hysteresis_db);
            // Use .round() to avoid short-but-nonzero hold times truncating to 0 samples.
            let hs = (bp.and_then(|p| p.hold_ms).unwrap_or(self.hold_ms)
                * 0.001
                * self.sample_rate as f32)
                .round() as usize;
            let use_measured_makeup = bp.is_some_and(|p| p.measured_auto_makeup);
            let auto_makeup_gain = if use_measured_makeup {
                // Measured makeup: will be computed per-frame below
                1.0
            } else if bp.is_some_and(|p| p.auto_makeup) {
                // Preserve the bounded static-makeup heuristic for existing
                // presets. This is not the downward-expansion transfer slope;
                // it estimates compensation without assuming an input level.
                let makeup_weight = 1.0 - 1.0 / rat.max(1.0);
                let avg_atten = rg.max(0.0) * makeup_weight * 0.5;
                fast_pow10(avg_atten / 20.0)
            } else {
                1.0
            };

            let use_rms = self.detection_mode == "rms";
            let bexp = &mut self.band_expanders[b];
            let off = b * stride;
            let mut band_max_abs = 0.0f32;

            // Peak detector fast release: 5 ms, independent of the expander's attack time.
            // Using attack_coeff here caused slow-attack settings to hold the peak envelope
            // high after the signal decays, preventing the gate from closing promptly.
            const PEAK_DETECTOR_RELEASE_MS: f32 = 5.0;
            let peak_release_coeff =
                (-1.0 / (PEAK_DETECTOR_RELEASE_MS * 0.001 * self.sample_rate as f32)).exp();

            for frame in 0..nf {
                let th = threshold_override.unwrap_or(self.automation_values[frame][0]);
                let opening = Self::opening_threshold(th, kn);
                let hpf_coeff = if self.sidechain_hpf_hz > 0.0 {
                    let rc = 1.0 / (std::f32::consts::TAU * self.sidechain_hpf_hz);
                    rc / (rc + 1.0 / self.sample_rate as f32)
                } else {
                    0.0
                };
                for ch in 0..self.channels {
                    let state_idx = b * self.channels + ch;
                    let input = self.band_buffers[off + frame * self.channels + ch];
                    let detector = if self.sidechain_hpf_hz > 0.0 {
                        let output = hpf_coeff
                            * (self.sidechain_hpf_y1[state_idx] + input
                                - self.sidechain_hpf_x1[state_idx]);
                        self.sidechain_hpf_x1[state_idx] = input;
                        self.sidechain_hpf_y1[state_idx] = output;
                        output
                    } else {
                        input
                    };
                    self.detector_frame[ch] = detector;
                }
                // Update per-channel peak envelope followers first.
                // Instant attack (sample-accurate), fast independent release.
                for ch in 0..self.channels {
                    let s = self.detector_frame[ch].abs();
                    bexp.peak_env[ch] = s.max(peak_release_coeff * bexp.peak_env[ch]);
                }

                let mut det_db = 0.0f32;
                if self.link_channels {
                    if use_rms {
                        let mut max_rms_db = -120.0f32;
                        for ch in 0..self.channels {
                            let s = self.detector_frame[ch];
                            let ch_db = self.level_detectors[b][ch].process(s);
                            max_rms_db = max_rms_db.max(ch_db);
                        }
                        det_db = max_rms_db;
                    } else {
                        let mut peak = 0.0f32;
                        for &peak_env_ch in bexp.peak_env.iter().take(self.channels) {
                            peak = peak.max(peak_env_ch);
                        }
                        det_db = 20.0 * fast_log10(peak.max(1e-10));
                    }
                }

                for ch in 0..self.channels {
                    let idx = off + frame * self.channels + ch;
                    let sample_abs = self.band_buffers[idx].abs();
                    band_max_abs = band_max_abs.max(sample_abs);

                    let db = if self.link_channels {
                        det_db
                    } else if use_rms {
                        self.level_detectors[b][ch].process(self.detector_frame[ch])
                    } else {
                        20.0 * fast_log10(bexp.peak_env[ch].max(1e-10))
                    };

                    let target = match bexp.gate_state[ch] {
                        GateState::Open => {
                            if db < opening {
                                bexp.gate_state[ch] = GateState::Hold;
                                bexp.hold_counter[ch] = hs;
                                0.0
                            } else {
                                0.0
                            }
                        }
                        GateState::Hold => {
                            if db >= opening {
                                bexp.gate_state[ch] = GateState::Open;
                                0.0
                            } else if bexp.hold_counter[ch] > 0 {
                                bexp.hold_counter[ch] -= 1;
                                0.0
                            } else if db < opening - hys {
                                bexp.gate_state[ch] = GateState::Closing;
                                Self::calculate_expansion_attenuation(db, th, rat, kn, rg)
                            } else {
                                0.0
                            }
                        }
                        GateState::Closing => {
                            if db >= opening {
                                bexp.gate_state[ch] = GateState::Open;
                                0.0
                            } else {
                                Self::calculate_expansion_attenuation(db, th, rat, kn, rg)
                            }
                        }
                    };

                    // target > envelope => attenuation increasing (closing -> release)
                    // target <= envelope => attenuation decreasing (opening -> attack)
                    let c = if target > bexp.envelope[ch] {
                        bexp.release_coeff
                    } else {
                        bexp.attack_coeff
                    };
                    bexp.envelope[ch] = target + c * (bexp.envelope[ch] - target);
                }

                // Update measured makeup tracker once per frame using the max
                // envelope across all channels.  Updating inside the per-channel
                // loop would interleave L/R values into a single tracker, causing
                // makeup gain to jitter on stereo material.
                if use_measured_makeup {
                    let max_env = (0..self.channels)
                        .map(|ch| bexp.envelope[ch])
                        .fold(0.0f32, f32::max);
                    self.measured_makeups[b].update(max_env);
                }

                for ch in 0..self.channels {
                    let idx = off + frame * self.channels + ch;
                    let gain_linear = fast_pow10(-bexp.envelope[ch] / 20.0);
                    let makeup = if use_measured_makeup {
                        self.measured_makeups[b].makeup_linear()
                    } else {
                        auto_makeup_gain
                    };
                    let sample = if use_lookahead {
                        self.lookahead_buffers[b][ch].push(self.band_buffers[idx])
                    } else {
                        self.band_buffers[idx]
                    };
                    self.band_buffers[idx] = sample * gain_linear * makeup;
                }
            }
            self.band_levels_db[b] = 20.0 * fast_log10(band_max_abs.max(1e-10));
        }

        // 4. Recombination with latency-compensated dry/wet mix.
        // When lookahead is active the wet path is delayed by lookahead_samples.
        // We push the dry signal through an equal-length delay so dry and wet
        // remain time-aligned, preventing comb-filter notches when mix < 1.0.
        for frame in 0..nf {
            let g_mix = self.automation_values[frame][1];
            for ch in 0..self.channels {
                let idx = frame * self.channels + ch;
                let mut s = 0.0f32;
                for b in 0..self.num_bands {
                    s += self.band_buffers[b * stride + idx];
                }
                let dry = if use_lookahead {
                    self.dry_lookahead_buffers[ch].push(self.dry_buffer[idx])
                } else {
                    self.dry_buffer[idx]
                };
                buffer[idx] = dry * (1.0 - g_mix) + s * g_mix;
            }
        }

        // Update diagnostic cache (throttled)
        self.cache_update_counter = self.cache_update_counter.saturating_add(nf);
        let cache_interval = (self.sample_rate as usize / 30).max(1);
        if self.cache_update_counter >= cache_interval {
            self.cache_update_counter %= cache_interval;
            for b in 0..self.num_bands {
                self.is_open_buffer[b] = self.band_expanders[b]
                    .gate_state
                    .iter()
                    .any(|&s| s != GateState::Closing);
                for ch in 0..self.channels {
                    self.attenuation_flattened[b * self.channels + ch] =
                        self.band_expanders[b].envelope[ch];
                }
            }
            let levels = &self.band_levels_db;
            let xovers = &self.crossover_frequencies;
            let open = &self.is_open_buffer;
            self.cache.update(|d| {
                d.update(&self.attenuation_flattened, open, levels, xovers);
            });
        }

        flush_denormals_inplace(buffer);
        Ok(nf)
    }
}

impl ParametricInPlacePlugin for MultibandExpanderPlugin {
    fn info(&self) -> PluginInfo {
        PluginInfo::new(
            if self.num_bands == 1 {
                "Expander"
            } else {
                "Multiband Expander"
            },
            env!("CARGO_PKG_VERSION"),
            "SotF",
        )
    }

    fn cost_class(&self) -> PluginCostClass {
        PluginCostClass::Dynamics
    }

    fn compile_metadata(&self) -> PluginCompileMetadata {
        let cost_class = if self.spectral.is_some() {
            PluginCostClass::Fft
        } else {
            PluginCostClass::Dynamics
        };
        PluginCompileMetadata::nonlinear(cost_class, None, self.latency_samples(), false)
    }

    fn channels(&self) -> usize {
        self.channels
    }
    fn parameter_schema(&self) -> ParameterSchema {
        self.cached_parameters.clone()
    }
    fn apply_values(&mut self, values: ParameterSet) -> PluginResult<()> {
        if self.drain_remaining.is_some() {
            return if values
                .iter()
                .all(|(id, value)| self.get_parameter(id).as_ref() == Some(value))
            {
                Ok(())
            } else {
                Err("reset the multiband expander before changing controls after drain".into())
            };
        }
        for (id, value) in values {
            self.set_parameter(id, value)?;
        }
        Ok(())
    }

    fn parametric_set_parameter(
        &mut self,
        id: ParameterId,
        value: ParameterValue,
    ) -> PluginResult<()> {
        let parameter = self
            .cached_parameters
            .iter()
            .find(|parameter| parameter.id == id)
            .ok_or_else(|| format!("Unknown parameter: {id}"))?;
        parameter
            .validate(&value)
            .map_err(|error| format!("{id}: {error}"))?;
        self.set_parameter(id, value)
    }

    fn parametric_get_parameter(&self, id: &ParameterId) -> Option<ParameterValue> {
        // Reject undeclared suffixes instead of letting the legacy band parser
        // interpret an unknown ID as an existing field.
        self.cached_parameters
            .iter()
            .find(|parameter| &parameter.id == id)?;
        self.get_parameter(id)
    }

    fn current_values(&self) -> ParameterSet {
        let mut values = ParameterSet::new();
        for param in &self.cached_parameters {
            if let Some(value) = self.get_parameter(&param.id) {
                values.insert(param.id.clone(), value);
            }
        }
        values
    }

    fn initialize(&mut self, sr: f64) -> PluginResult<()> {
        if !sr.is_finite() || sr <= 0.0 {
            return Err("multiband expander requires a positive sample rate".into());
        }
        self.sample_rate = sr;
        self.build_crossovers();
        self.update_coefficients();
        self.threshold_smoother.set_time(20.0, sr);
        self.mix_smoother.set_time(20.0, sr);
        for s in &mut self.xover_smoothers {
            *s = LogSmoother::new(s.target(), 50.0, sr);
        }

        // Reinitialize measured makeup smoothing for new sample rate
        for mm in &mut self.measured_makeups {
            mm.set_smoothing(1000.0, sr);
        }

        // Reinitialize level detectors for new sample rate
        let det_mode = parse_detection_mode(&self.detection_mode).unwrap_or(DetectionMode::Peak);
        for band_dets in &mut self.level_detectors {
            for det in band_dets {
                *det = LevelDetector::new(det_mode, sr);
            }
        }

        // Resize lookahead buffers for new sample rate
        let max_la_samples = (MAX_LOOKAHEAD_MS * 0.001 * sr as f32).round() as usize;
        for band_bufs in &mut self.lookahead_buffers {
            for buf in band_bufs {
                buf.resize(max_la_samples, 1);
            }
        }
        // Resize dry lookahead buffers to match band lookahead buffers.
        for buf in &mut self.dry_lookahead_buffers {
            buf.resize(max_la_samples, 1);
        }
        self.update_lookahead_delay();

        // Pre-allocate buffers for real-time safety.
        let max_frames = MAX_BLOCK_FRAMES;
        let stride = max_frames * self.channels;
        self.band_buffers.resize(self.num_bands * stride, 0.0);
        self.dry_buffer.resize(max_frames * self.channels, 0.0);
        self.automation_values.resize(max_frames, [0.0; 2]);

        // (Re-)initialize spectral state if mode is active
        if self.processing_mode == "spectral" {
            let fft_size = 1024;
            let mut ss = SpectralState::new(
                fft_size,
                self.channels,
                sr,
                &self.crossover_frequencies,
                self.num_bands,
            );
            ss.update_band_coefficients(
                self.num_bands,
                &self.band_params,
                self.attack_ms,
                self.release_ms,
                sr,
            );
            self.spectral = Some(ss);
        }

        self.initialized = true;
        // Reset all state after (re-)initialization to eliminate transient artifacts.
        self.reset();

        Ok(())
    }
    fn reset(&mut self) {
        self.has_input = false;
        self.drain_remaining = None;
        for b in &mut self.band_expanders {
            b.reset();
        }
        for mm in &mut self.measured_makeups {
            mm.reset();
        }
        for band_dets in &mut self.level_detectors {
            for det in band_dets {
                det.reset();
            }
        }
        for band_bufs in &mut self.lookahead_buffers {
            for buf in band_bufs {
                buf.reset();
            }
        }
        for buf in &mut self.dry_lookahead_buffers {
            buf.reset();
        }
        self.band_buffers.fill(0.0);
        self.dry_buffer.fill(0.0);
        for crossover in &mut self.crossover_points {
            crossover.reset();
        }
        for comps in &mut self.allpass_compensators {
            for c in comps {
                c.reset();
            }
        }
        let threshold = self.threshold_smoother.target();
        self.threshold_smoother.reset(threshold);
        let mix = self.mix_smoother.target();
        self.mix_smoother.reset(mix);
        for smoother in &mut self.xover_smoothers {
            let target = smoother.target();
            smoother.reset(target);
        }
        self.cache_update_counter = 0;
        self.band_levels_db.fill(-120.0);
        self.attenuation_flattened.fill(0.0);
        self.is_open_buffer.fill(false);
        self.sidechain_hpf_x1.fill(0.0);
        self.sidechain_hpf_y1.fill(0.0);

        if let Some(ss) = &mut self.spectral {
            ss.reset();
        }
        #[cfg(feature = "qa")]
        if let Some(mode) = &mut self.denoising {
            mode.reset();
        }
    }

    fn latency_samples(&self) -> usize {
        if let Some(ss) = &self.spectral {
            ss.fft_size
        } else if self.lookahead_ms > 0.0 {
            // An active ring clamps positive sub-sample delays to one frame.
            self.dry_lookahead_buffers
                .first()
                .map_or(0, LookaheadBuffer::delay)
        } else {
            0
        }
    }

    fn process_in_place(
        &mut self,
        buffer: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<usize> {
        if context.num_frames > 0 && self.drain_remaining.is_some() {
            return Err("reset the multiband expander before processing after drain".into());
        }
        let frames = self.process_stream(buffer, context)?;
        self.has_input |= frames > 0;
        Ok(frames)
    }

    fn tail_length(&self) -> TailLength {
        if self.initialized
            && let Some(ss) = &self.spectral
            && (ss.drain_full_support
                || !(self.mix_smoother.current() == 0.0 && self.mix_smoother.target() == 0.0))
        {
            return TailLength::Finite((2 * ss.fft_size - 1) as u64);
        }
        if let Some(frames) = self.finite_response_frames() {
            TailLength::Finite(frames as u64)
        } else if !self.initialized || self.processing_mode == "spectral" {
            TailLength::Unknown
        } else {
            TailLength::Infinite
        }
    }

    fn drain_output_frames_max(&self) -> usize {
        if self.processing_mode == "spectral" {
            // Structural capacity is available before input, including dry mode,
            // so wrappers can prepare before the finite epoch begins.
            MAX_DRAIN_FRAMES
        } else {
            self.finite_response_frames()
                .map_or(0, |frames| frames.min(MAX_DRAIN_FRAMES))
        }
    }

    fn drain_call_bound(&self) -> Option<std::num::NonZeroU64> {
        if !self.initialized {
            return None;
        }
        let remaining = if self.has_input {
            self.finite_response_frames()
                .map_or(0, |support| self.drain_remaining.unwrap_or(support))
        } else {
            0
        };
        let cached = self
            .spectral
            .as_ref()
            .map_or(0, |ss| ss.drain_frames - ss.drain_read);
        // Remaining includes unread canonical output. A partial cached hop
        // needs its own call before the next refill can advance the DSP.
        let calls =
            usize::from(cached != 0) + remaining.saturating_sub(cached).div_ceil(MAX_DRAIN_FRAMES);
        std::num::NonZeroU64::new(calls.max(1) as u64)
    }

    fn drain(
        &mut self,
        output: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<PluginDrainResult> {
        if !self.initialized || context.sample_rate != self.sample_rate {
            return Err("multiband expander drain requires the initialized sample rate".into());
        }
        if self.channels == 0 || !output.len().is_multiple_of(self.channels) {
            return Err("multiband expander drain requires whole output frames".into());
        }
        if !self.has_input || self.drain_remaining == Some(0) {
            return Ok(PluginDrainResult::COMPLETE);
        }
        let Some(bound) = self.finite_response_frames() else {
            // Preserve legacy EOS behavior for recursive wet paths. A finite
            // rendering policy remains unresolved; metadata never claims zero.
            return Ok(PluginDrainResult::COMPLETE);
        };
        let remaining = self.drain_remaining.unwrap_or(bound);
        if remaining == 0 {
            self.drain_remaining = Some(0);
            return Ok(PluginDrainResult::COMPLETE);
        }
        let frames = remaining
            .min(MAX_DRAIN_FRAMES)
            .min(output.len() / self.channels);
        if frames == 0 {
            return Err("multiband expander drain needs output capacity".into());
        }
        if self.spectral.is_some() {
            return self.drain_spectral(output, context, remaining);
        }
        let samples = frames * self.channels;
        output[..samples].fill(0.0);
        let mut drain_context = *context;
        drain_context.num_frames = frames;
        self.process_stream(&mut output[..samples], &drain_context)?;
        self.drain_remaining = Some(remaining - frames);
        Ok(PluginDrainResult {
            frames,
            complete: remaining == frames,
        })
    }

    fn get_data(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        Some(self.cache.load() as Arc<dyn Any + Send + Sync>)
    }
}

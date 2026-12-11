use super::crossfeed_plugin_params::CrossfeedPluginParams;
use super::delay_line::DelayLine;
use super::misc::compute_differential_itd_ms;
use super::types::CrossfeedMode;
use super::types::CrossfeedPreset;
use crate::params::PARAMS as CF;
use math_audio_dsp::fast_math::fast_pow10;
use math_audio_iir_fir::{Biquad, BiquadCoefficients};
use sotf_host::lr4_crossover::Lr4Crossover;
use sotf_host::param_bridge;
use sotf_host::parameters::{Parameter, ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::parametric_plugin::{ParameterSchema, ParameterSet};
use sotf_host::plugin::{
    PluginCompileMetadata, PluginCostClass, PluginInfo, PluginResult, ProcessContext,
};
use sotf_host::simd::{deinterleave_stereo, enable_ftz_daz, interleave_stereo};
use sotf_host::smoothing::Smoother;

const BAUER_FILTER_TRANSITION_SAMPLES: usize = 128;
// The parameter schema exposes -60 dB as a finite, serializable Off endpoint.
// Treating it as exactly zero avoids a residual crossfeed path while retaining
// a normal float range for hosts and presets.
const MB_FEED_OFF_DB: f32 = -60.0;
const HRTF_SHADOW_CUTOFF_HZ: f64 = 700.0;
const HRTF_BASE_ITD_MS: f32 = 0.25;
const HRTF_CROSSFEED_GAIN: f32 = 0.354_813_4; // -9 dB

// Double-precision control state keeps the 20 ms mix trajectory accurate even
// at high sample rates. Snap only below one f32 epsilon of the full [0, 1] range.
pub(super) struct MixSmoother {
    current: f64,
    target: f64,
    coefficient: f64,
}

impl MixSmoother {
    fn new(value: f32, sample_rate: f64) -> Self {
        Self {
            current: f64::from(value),
            target: f64::from(value),
            coefficient: (-1.0 / (0.020 * sample_rate)).exp(),
        }
    }

    fn set_target(&mut self, value: f32) {
        self.target = f64::from(value);
    }

    fn reset(&mut self, value: f32) {
        self.current = f64::from(value);
        self.target = self.current;
    }

    fn advance(&mut self) -> f32 {
        self.current = self.target + self.coefficient * (self.current - self.target);
        if (self.current - self.target).abs() < f64::from(f32::EPSILON) {
            self.current = self.target;
        }
        self.current as f32
    }
}

pub struct CrossfeedPlugin {
    pub(super) sample_rate: f64,
    initialized: bool,
    pub(super) params: CrossfeedPluginParams,

    // Bauer: low-shelf cut on the difference signal (L-R)
    pub(super) bauer_shelf: Biquad,
    bauer_coefficients: BiquadCoefficients<f64>,
    bauer_transition_target: BiquadCoefficients<f64>,
    bauer_transition_remaining: usize,

    pub(super) meier_lpf_l: Biquad,
    pub(super) meier_lpf_r: Biquad,
    pub(super) meier_allpass_l: Biquad,
    pub(super) meier_allpass_r: Biquad,

    // Compact parametric far-ear HRTF: head-shadow low-pass per cross-ear path.
    pub(super) hrtf_shadow_l: Biquad,
    pub(super) hrtf_shadow_r: Biquad,

    // Multiband: true LR4 crossover (3-band: low/mid/high)
    pub(super) mb_low_l: Lr4Crossover<f32>,
    pub(super) mb_high_l: Lr4Crossover<f32>,
    pub(super) mb_low_r: Lr4Crossover<f32>,
    pub(super) mb_high_r: Lr4Crossover<f32>,

    // ITD delay lines (one per crossfeed path)
    pub(super) itd_delay_l: DelayLine,
    pub(super) itd_delay_r: DelayLine,

    // Pre-allocated flat buffers for deinterleaved processing
    pub(super) dry_l: Vec<f32>,
    pub(super) dry_r: Vec<f32>,
    pub(super) wet_l: Vec<f32>,
    pub(super) wet_r: Vec<f32>,

    pub(super) mb_feed_linear: [f32; 3],
    // Constant-power normalization per band. Keeping this per-band prevents
    // changing one feed control from attenuating unrelated frequency bands.
    pub(super) mb_wet_norm: [f32; 3],

    // Auto gain helper
    pub(super) auto_gain: sotf_host::auto_gain::AutoGain,
    // Preserve sanitized input while the complete raw callback and mix ramp run.
    auto_gain_reference: Vec<f32>,
    // Accepted AutoGain-enabled frames since the last completed 10 Hz interval.
    // Disabled AutoGain freezes its meter history and this clock together.
    auto_gain_frames: usize,

    // Smoothing
    pub(super) mix_smoother: MixSmoother,
    pub(super) yaw_smoother: Smoother,
    pub(super) cached_parameters: Vec<Parameter>,
}

impl CrossfeedPlugin {
    pub fn new(params: CrossfeedPluginParams) -> Result<Self, String> {
        let sr = 44_100.0;
        Self::validate_params(&params, sr)?;
        let cap = params.max_block_frames;
        let bauer_shelf = Biquad::new(
            math_audio_iir_fir::BiquadFilterType::Lowshelf,
            f64::from(params.bauer_fcut_hz),
            sr,
            0.707,
            -f64::from(params.bauer_feed_db),
        );
        let bauer_coefficients = bauer_shelf.coefficients();
        let mut plugin = Self {
            sample_rate: sr,
            initialized: false,
            params: params.clone(),

            // Bauer: low-shelf cut on the difference signal
            bauer_shelf,
            bauer_coefficients,
            bauer_transition_target: bauer_coefficients,
            bauer_transition_remaining: 0,

            meier_lpf_l: Biquad::new(
                math_audio_iir_fir::BiquadFilterType::Lowpass,
                650.0,
                sr,
                0.707,
                0.0,
            ),
            meier_lpf_r: Biquad::new(
                math_audio_iir_fir::BiquadFilterType::Lowpass,
                650.0,
                sr,
                0.707,
                0.0,
            ),
            meier_allpass_l: Biquad::new(
                math_audio_iir_fir::BiquadFilterType::AllPass,
                1000.0,
                sr,
                0.5,
                0.0,
            ),
            meier_allpass_r: Biquad::new(
                math_audio_iir_fir::BiquadFilterType::AllPass,
                1000.0,
                sr,
                0.5,
                0.0,
            ),
            hrtf_shadow_l: Biquad::new(
                math_audio_iir_fir::BiquadFilterType::Lowpass,
                HRTF_SHADOW_CUTOFF_HZ,
                sr,
                0.707,
                0.0,
            ),
            hrtf_shadow_r: Biquad::new(
                math_audio_iir_fir::BiquadFilterType::Lowpass,
                HRTF_SHADOW_CUTOFF_HZ,
                sr,
                0.707,
                0.0,
            ),

            // Multiband: true LR4 crossover with 2 crossover points → 3 bands
            mb_low_l: Lr4Crossover::new(params.mb_low_freq_hz, sr as f32, 1),
            mb_high_l: Lr4Crossover::new(params.mb_mid_high_freq_hz, sr as f32, 1),
            mb_low_r: Lr4Crossover::new(params.mb_low_freq_hz, sr as f32, 1),
            mb_high_r: Lr4Crossover::new(params.mb_mid_high_freq_hz, sr as f32, 1),

            // ITD delay lines
            itd_delay_l: DelayLine::new(params.itd_delay_ms, sr),
            itd_delay_r: DelayLine::new(params.itd_delay_ms, sr),

            dry_l: vec![0.0; cap],
            dry_r: vec![0.0; cap],
            wet_l: vec![0.0; cap],
            wet_r: vec![0.0; cap],
            mb_feed_linear: [
                fast_pow10(params.mb_low_feed_db / 20.0),
                fast_pow10(params.mb_mid_feed_db / 20.0),
                fast_pow10(params.mb_high_feed_db / 20.0),
            ],
            mb_wet_norm: [1.0; 3],

            auto_gain: sotf_host::auto_gain::AutoGain::new(
                2,
                sr,
                sotf_host::auto_gain::AutoGainParams {
                    enabled: params.autogain_enabled,
                    loudness_type: Default::default(),
                    max_gain_db: params.autogain_max_gain_db,
                    smoothing_ms: params.autogain_smoothing_ms,
                },
            )?,
            auto_gain_reference: vec![0.0; cap * 2],
            auto_gain_frames: 0,
            mix_smoother: MixSmoother::new(params.mix, sr),
            yaw_smoother: Smoother::new(params.head_yaw_deg, 10.0, sr),
            cached_parameters: Vec::new(),
        };

        plugin
            .auto_gain
            .set_target_lufs(Some(params.autogain_target_lufs))?;
        plugin.update_mb_feed_cache();
        plugin.rebuild_cached_parameters();

        Ok(plugin)
    }

    fn validate_params(params: &CrossfeedPluginParams, sample_rate: f64) -> PluginResult<()> {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err("sample rate must be greater than zero".to_string());
        }
        if params.max_block_frames == 0 || params.max_block_frames > 1_048_576 {
            return Err("max_block_frames must be within 1..=1048576".to_string());
        }
        let finite_range = |name: &str, value: f32, min: f32, max: f32| {
            if !value.is_finite() || !(min..=max).contains(&value) {
                Err(format!("{name} must be finite and within {min}..={max}"))
            } else {
                Ok(())
            }
        };
        finite_range("mix", params.mix, 0.0, 1.0)?;
        finite_range("bauer_fcut_hz", params.bauer_fcut_hz, 400.0, 1000.0)?;
        finite_range("bauer_feed_db", params.bauer_feed_db, 0.0, 15.0)?;
        finite_range("meier_level", params.meier_level, 0.0, 100.0)?;
        finite_range("mb_low_freq_hz", params.mb_low_freq_hz, 50.0, 500.0)?;
        finite_range(
            "mb_mid_high_freq_hz",
            params.mb_mid_high_freq_hz,
            2000.0,
            15000.0,
        )?;
        finite_range(
            "mb_low_feed_db",
            params.mb_low_feed_db,
            MB_FEED_OFF_DB,
            15.0,
        )?;
        finite_range(
            "mb_mid_feed_db",
            params.mb_mid_feed_db,
            MB_FEED_OFF_DB,
            15.0,
        )?;
        finite_range(
            "mb_high_feed_db",
            params.mb_high_feed_db,
            MB_FEED_OFF_DB,
            15.0,
        )?;
        finite_range("itd_delay_ms", params.itd_delay_ms, 0.0, 1.0)?;
        finite_range("head_yaw_deg", params.head_yaw_deg, -90.0, 90.0)?;
        finite_range(
            "autogain_target_lufs",
            params.autogain_target_lufs,
            -40.0,
            -12.0,
        )?;
        finite_range(
            "autogain_max_gain_db",
            params.autogain_max_gain_db,
            0.0,
            24.0,
        )?;
        finite_range(
            "autogain_smoothing_ms",
            params.autogain_smoothing_ms,
            10.0,
            5000.0,
        )?;
        if params.mb_low_freq_hz >= params.mb_mid_high_freq_hz {
            return Err("multiband crossover frequencies must be strictly ascending".to_string());
        }
        // Frequencies at or above Nyquist are not a configuration error: a
        // host may activate at any positive sample rate, and the stored
        // parameter must survive a later return to a higher rate. The
        // biquad/LR4 design clamps the effective frequency into the open
        // Nyquist interval, so only absolute ranges are validated here.
        Ok(())
    }

    /// Get the f64 value of parameter at PARAMS index.
    /// Order must match `params::PARAMS` exactly.
    pub(super) fn param_value(&self, index: usize) -> Option<f64> {
        match index {
            0 => Some(self.params.mode as usize as f64),
            1 => Some(self.params.preset as usize as f64),
            2 => Some(if self.params.enabled { 1.0 } else { 0.0 }),
            3 => Some(f64::from(self.params.mix)),
            4 => Some(f64::from(self.params.bauer_fcut_hz)),
            5 => Some(f64::from(self.params.bauer_feed_db)),
            6 => Some(f64::from(self.params.meier_level)),
            7 => Some(f64::from(self.params.mb_low_freq_hz)),
            8 => Some(f64::from(self.params.mb_mid_high_freq_hz)),
            9 => Some(f64::from(self.params.mb_low_feed_db)),
            10 => Some(f64::from(self.params.mb_mid_feed_db)),
            11 => Some(f64::from(self.params.mb_high_feed_db)),
            12 => Some(f64::from(self.params.itd_delay_ms)),
            13 => Some(if self.params.autogain_enabled {
                1.0
            } else {
                0.0
            }),
            14 => Some(f64::from(self.params.autogain_target_lufs)),
            15 => Some(f64::from(self.params.autogain_max_gain_db)),
            16 => Some(f64::from(self.params.autogain_smoothing_ms)),
            17 => Some(f64::from(self.params.head_yaw_deg)),
            _ => None,
        }
    }

    /// Set the f64 value of parameter at PARAMS index.
    /// Order must match `params::PARAMS` exactly.
    fn set_param_value_on(params: &mut CrossfeedPluginParams, index: usize, value: f64) {
        match index {
            0 => {
                params.mode = match value as usize {
                    0 => CrossfeedMode::Off,
                    1 => CrossfeedMode::Bauer,
                    2 => CrossfeedMode::Meier,
                    3 => CrossfeedMode::Mb,
                    4 => CrossfeedMode::Hrtf,
                    _ => CrossfeedMode::Off,
                };
            }
            1 => {
                params.preset = match value as usize {
                    0 => CrossfeedPreset::Default,
                    1 => CrossfeedPreset::Cmoy,
                    2 => CrossfeedPreset::Meier,
                    3 => CrossfeedPreset::Mb,
                    4 => CrossfeedPreset::Off,
                    5 => CrossfeedPreset::Hrtf,
                    _ => CrossfeedPreset::Default,
                };
            }
            2 => params.enabled = CF[2].clamp_f64(value) > 0.5,
            3 => params.mix = CF[3].clamp_f64(value) as f32,
            4 => params.bauer_fcut_hz = CF[4].clamp_f64(value) as f32,
            5 => params.bauer_feed_db = CF[5].clamp_f64(value) as f32,
            6 => params.meier_level = CF[6].clamp_f64(value) as f32,
            7 => params.mb_low_freq_hz = CF[7].clamp_f64(value) as f32,
            8 => params.mb_mid_high_freq_hz = CF[8].clamp_f64(value) as f32,
            9 => params.mb_low_feed_db = CF[9].clamp_f64(value) as f32,
            10 => params.mb_mid_feed_db = CF[10].clamp_f64(value) as f32,
            11 => params.mb_high_feed_db = CF[11].clamp_f64(value) as f32,
            12 => params.itd_delay_ms = CF[12].clamp_f64(value) as f32,
            13 => params.autogain_enabled = CF[13].clamp_f64(value) > 0.5,
            14 => params.autogain_target_lufs = CF[14].clamp_f64(value) as f32,
            15 => params.autogain_max_gain_db = CF[15].clamp_f64(value) as f32,
            16 => params.autogain_smoothing_ms = CF[16].clamp_f64(value) as f32,
            17 => params.head_yaw_deg = CF[17].clamp_f64(value) as f32,
            _ => {}
        }
    }

    pub(super) fn rebuild_cached_parameters(&mut self) {
        self.cached_parameters = param_bridge::build_parameters(CF, |i| self.param_value(i));
        // The bridge does not copy spec groups into cached metadata; restore
        // the long-standing Head Tracking group for the yaw control so its
        // descriptor is unchanged by PARAMS registration.
        if let Some(yaw) = self
            .cached_parameters
            .iter_mut()
            .find(|param| param.id.as_str() == "head_yaw_deg")
        {
            yaw.group = CF[17].group.to_string();
        }
    }

    pub(super) fn update_mb_feed_cache(&mut self) {
        let feed_linear = |db: f32| {
            if db <= MB_FEED_OFF_DB {
                0.0
            } else {
                fast_pow10(db / 20.0)
            }
        };
        self.mb_feed_linear = [
            feed_linear(self.params.mb_low_feed_db),
            feed_linear(self.params.mb_mid_feed_db),
            feed_linear(self.params.mb_high_feed_db),
        ];
        self.mb_wet_norm = self
            .mb_feed_linear
            .map(|feed| 1.0 / (1.0 + feed * feed).sqrt());
    }

    pub(super) fn update_bauer_filter(&mut self) {
        let sr = self.sample_rate;
        self.bauer_shelf.update_params(
            math_audio_iir_fir::BiquadFilterType::Lowshelf,
            f64::from(self.params.bauer_fcut_hz),
            sr,
            0.707,
            -f64::from(self.params.bauer_feed_db),
        );
        self.bauer_coefficients = self.bauer_shelf.coefficients();
        self.bauer_transition_target = self.bauer_coefficients;
        self.bauer_transition_remaining = 0;
    }

    fn transition_bauer_filter(&mut self) {
        self.bauer_transition_target = Biquad::new(
            math_audio_iir_fir::BiquadFilterType::Lowshelf,
            f64::from(self.params.bauer_fcut_hz),
            self.sample_rate,
            0.707,
            -f64::from(self.params.bauer_feed_db),
        )
        .coefficients();
        self.bauer_transition_remaining = BAUER_FILTER_TRANSITION_SAMPLES;
    }

    #[inline(always)]
    fn process_bauer_filter(&mut self, input: f64) -> f64 {
        if self.bauer_transition_remaining == 0 {
            return self.bauer_shelf.process(input);
        }
        let progress = (BAUER_FILTER_TRANSITION_SAMPLES - self.bauer_transition_remaining + 1)
            as f64
            / BAUER_FILTER_TRANSITION_SAMPLES as f64;
        let coefficients = self
            .bauer_coefficients
            .lerp(&self.bauer_transition_target, progress);
        let output = self
            .bauer_shelf
            .process_with_coefficients(input, &coefficients);
        self.bauer_coefficients = coefficients;
        self.bauer_transition_remaining -= 1;
        if self.bauer_transition_remaining == 0 {
            self.bauer_coefficients = self.bauer_transition_target;
            // Keep Biquad metadata and coefficient caches synchronized while
            // preserving the state updated by process_with_coefficients.
            self.bauer_shelf.update_params(
                math_audio_iir_fir::BiquadFilterType::Lowshelf,
                f64::from(self.params.bauer_fcut_hz),
                self.sample_rate,
                0.707,
                -f64::from(self.params.bauer_feed_db),
            );
        }
        output
    }

    pub(super) fn update_meier_filters(&mut self) {
        let sr = self.sample_rate;
        self.meier_lpf_l = Biquad::new(
            math_audio_iir_fir::BiquadFilterType::Lowpass,
            650.0,
            sr,
            0.707,
            0.0,
        );
        self.meier_lpf_r = Biquad::new(
            math_audio_iir_fir::BiquadFilterType::Lowpass,
            650.0,
            sr,
            0.707,
            0.0,
        );
        self.meier_allpass_l = Biquad::new(
            math_audio_iir_fir::BiquadFilterType::AllPass,
            1000.0,
            sr,
            0.5,
            0.0,
        );
        self.meier_allpass_r = Biquad::new(
            math_audio_iir_fir::BiquadFilterType::AllPass,
            1000.0,
            sr,
            0.5,
            0.0,
        );
        self.hrtf_shadow_l = Biquad::new(
            math_audio_iir_fir::BiquadFilterType::Lowpass,
            HRTF_SHADOW_CUTOFF_HZ,
            sr,
            0.707,
            0.0,
        );
        self.hrtf_shadow_r = Biquad::new(
            math_audio_iir_fir::BiquadFilterType::Lowpass,
            HRTF_SHADOW_CUTOFF_HZ,
            sr,
            0.707,
            0.0,
        );
    }

    pub(super) fn update_mb_filters_for_rate(&mut self) {
        // Initialization-only: Lr4Crossover bakes the construction sample
        // rate into its coefficients and set_frequency never revisits it,
        // so a plain coefficient update would leave crossovers designed for
        // the wrong rate. Rebuild the banks at the actual rate; automation
        // keeps the state-preserving set_frequency path below.
        let sr = self.sample_rate as f32;
        self.mb_low_l.reinit(self.params.mb_low_freq_hz, sr, 1);
        self.mb_high_l
            .reinit(self.params.mb_mid_high_freq_hz, sr, 1);
        self.mb_low_r.reinit(self.params.mb_low_freq_hz, sr, 1);
        self.mb_high_r
            .reinit(self.params.mb_mid_high_freq_hz, sr, 1);
    }

    pub(super) fn update_mb_filters(&mut self) {
        // Reinitializing the bank discards its delay history and clicks on
        // automation. The crossover API updates coefficients in place.
        self.mb_low_l.set_frequency(self.params.mb_low_freq_hz);
        self.mb_high_l
            .set_frequency(self.params.mb_mid_high_freq_hz);
        self.mb_low_r.set_frequency(self.params.mb_low_freq_hz);
        self.mb_high_r
            .set_frequency(self.params.mb_mid_high_freq_hz);
    }

    pub(super) fn update_filters(&mut self) {
        self.update_bauer_filter();
        self.update_meier_filters();
        // Initialization-only (this function runs solely from initialize):
        // rebuild the multiband banks at the actual rate. Automation uses
        // update_mb_filters directly and must keep its delay history.
        self.update_mb_filters_for_rate();
    }

    /// Advance head-yaw smoothing and update both fractional ITD paths for one
    /// audio sample.  `DelayLine::set_delay` does not resize when the sample rate
    /// is unchanged (the normal realtime case), so this keeps automation
    /// allocation-free while making the delay trajectory independent of the
    /// host callback partition.
    #[inline(always)]
    fn advance_itd_with_base(&mut self, base_itd_ms: f32) {
        let smoothed_yaw = self.yaw_smoother.advance();
        let (itd_l, itd_r) = compute_differential_itd_ms(smoothed_yaw, self.params.itd_delay_ms);
        let itd_l = (itd_l + base_itd_ms).min(1.0);
        let itd_r = (itd_r + base_itd_ms).min(1.0);
        self.itd_delay_l.set_delay(itd_l, self.sample_rate);
        self.itd_delay_r.set_delay(itd_r, self.sample_rate);
    }

    #[inline(always)]
    fn advance_itd(&mut self) {
        self.advance_itd_with_base(0.0);
    }

    #[inline(always)]
    pub(super) fn process_bauer(&mut self, nf: usize) {
        for i in 0..nf {
            let x_l = self.dry_l[i];
            let x_r = self.dry_r[i];
            // Low-shelf cut on the difference signal: reduces stereo width at low frequencies
            let diff = x_l - x_r;
            let diff_f = self.process_bauer_filter(f64::from(diff)) as f32;
            // Crossfeed is derived from the part of the difference signal that was removed
            let mut cross_r = (diff_f - diff) * 0.5;
            let mut cross_l = (diff - diff_f) * 0.5;
            // Apply ITD delay to the crossfeed path
            self.advance_itd();
            cross_r = self.itd_delay_r.process(cross_r);
            cross_l = self.itd_delay_l.process(cross_l);
            self.wet_l[i] = x_l + cross_r;
            self.wet_r[i] = x_r + cross_l;
        }
    }

    #[inline(always)]
    pub(super) fn process_meier(&mut self, nf: usize) {
        let feed = self.params.meier_level / 100.0;
        for i in 0..nf {
            let mut cross_r =
                self.meier_allpass_r
                    .process(self.meier_lpf_r.process(f64::from(self.dry_r[i]))) as f32;
            let mut cross_l =
                self.meier_allpass_l
                    .process(self.meier_lpf_l.process(f64::from(self.dry_l[i]))) as f32;
            self.advance_itd();
            cross_r = self.itd_delay_r.process(cross_r);
            cross_l = self.itd_delay_l.process(cross_l);
            self.wet_l[i] = self.dry_l[i] + feed * cross_r;
            self.wet_r[i] = self.dry_r[i] + feed * cross_l;
        }
    }

    #[inline(always)]
    pub(super) fn process_mb(&mut self, nf: usize) {
        let [fl, fm, fh] = self.mb_feed_linear;
        let [norm_l, norm_m, norm_h] = self.mb_wet_norm;

        for i in 0..nf {
            let (low_l, carry_l) = self.mb_low_l.process(self.dry_l[i], 0);
            let (mid_l, high_l) = self.mb_high_l.process(carry_l, 0);
            let (low_r, carry_r) = self.mb_low_r.process(self.dry_r[i], 0);
            let (mid_r, high_r) = self.mb_high_r.process(carry_r, 0);

            // Compute crossfeed signal per band
            let mut cross_l = norm_l * fl * low_l + norm_m * fm * mid_l + norm_h * fh * high_l;
            let mut cross_r = norm_l * fl * low_r + norm_m * fm * mid_r + norm_h * fh * high_r;

            // Apply ITD delay to the crossfeed path
            self.advance_itd();
            cross_l = self.itd_delay_l.process(cross_l);
            cross_r = self.itd_delay_r.process(cross_r);

            // Mix crossfeed from opposite channel with headroom normalization.
            self.wet_l[i] = norm_l * low_l + norm_m * mid_l + norm_h * high_l + cross_r;
            self.wet_r[i] = norm_l * low_r + norm_m * mid_r + norm_h * high_r + cross_l;
        }
    }

    /// Compact parametric HRTF crossfeed. A 700 Hz head-shadow low-pass and
    /// 0.25 ms interaural path feed the opposite ear at -9 dB. Removing the
    /// same contribution from the near ear preserves L+R sample-for-sample.
    /// The undelayed dry path makes the plugin latency zero.
    #[inline(always)]
    pub(super) fn process_hrtf(&mut self, nf: usize) {
        for i in 0..nf {
            let mut left_to_right = self.hrtf_shadow_l.process(f64::from(self.dry_l[i])) as f32;
            let mut right_to_left = self.hrtf_shadow_r.process(f64::from(self.dry_r[i])) as f32;
            self.advance_itd_with_base(HRTF_BASE_ITD_MS);
            left_to_right = self.itd_delay_l.process(left_to_right) * HRTF_CROSSFEED_GAIN;
            right_to_left = self.itd_delay_r.process(right_to_left) * HRTF_CROSSFEED_GAIN;
            self.wet_l[i] = self.dry_l[i] - left_to_right + right_to_left;
            self.wet_r[i] = self.dry_r[i] + left_to_right - right_to_left;
        }
    }
}

impl ParametricInPlacePlugin for CrossfeedPlugin {
    fn info(&self) -> PluginInfo {
        let mode_str = match self.params.mode {
            CrossfeedMode::Off => "Off",
            CrossfeedMode::Bauer => "Bauer",
            CrossfeedMode::Meier => "Meier",
            CrossfeedMode::Mb => "Multiband",
            CrossfeedMode::Hrtf => "HRTF",
        };
        PluginInfo::new("Crossfeed", env!("CARGO_PKG_VERSION"), "SotF")
            .with_description(format!("Headphone crossfeed ({mode_str})"))
    }

    fn cost_class(&self) -> PluginCostClass {
        PluginCostClass::Iir
    }

    fn compile_metadata(&self) -> PluginCompileMetadata {
        if self.params.autogain_enabled {
            return PluginCompileMetadata::boundary(PluginCostClass::Iir, 0);
        }
        PluginCompileMetadata::linear_transform(PluginCostClass::Iir, None, 0, true, true, false)
    }

    fn channels(&self) -> usize {
        2
    }

    fn parameter_schema(&self) -> ParameterSchema {
        self.cached_parameters.clone()
    }

    fn parametric_get_parameter(&self, id: &ParameterId) -> Option<ParameterValue> {
        param_bridge::get_parameter(CF, id, |i| self.param_value(i))
    }

    fn current_values(&self) -> ParameterSet {
        let mut values = ParameterSet::new();
        for param in &self.cached_parameters {
            if let Some(v) = param_bridge::get_parameter(CF, &param.id, |i| self.param_value(i)) {
                values.insert(param.id.clone(), v);
            }
        }
        values
    }

    fn apply_values(&mut self, values: ParameterSet) -> PluginResult<()> {
        let mut candidate = self.params.clone();
        let mut bauer_filter_dirty = false;
        let mut mb_filters_dirty = false;
        let mut mb_feed_dirty = false;
        let mut mix_dirty = false;
        let mut autogain_dirty = false;
        let mut mode_dirty = false;
        let mut yaw_dirty = false;

        // Presets are complete states, not display-only selectors. Apply one first so any
        // additional values in the same host update intentionally override the preset.
        if let Some((_, value)) = values.iter().find(|(id, _)| id.as_str() == "preset") {
            let index = value
                .as_int()
                .ok_or_else(|| "preset must be an integer".to_string())?;
            let preset = match index {
                0 => CrossfeedPreset::Default,
                1 => CrossfeedPreset::Cmoy,
                2 => CrossfeedPreset::Meier,
                3 => CrossfeedPreset::Mb,
                4 => CrossfeedPreset::Off,
                5 => CrossfeedPreset::Hrtf,
                _ => return Err(format!("invalid crossfeed preset index: {index}")),
            };
            let max_block_frames = candidate.max_block_frames;
            candidate = CrossfeedPluginParams::from_preset(preset);
            candidate.max_block_frames = max_block_frames;
            mode_dirty = true;
            bauer_filter_dirty = true;
            mb_filters_dirty = true;
            mb_feed_dirty = true;
            mix_dirty = true;
            autogain_dirty = true;
            yaw_dirty = true;
        }

        for (id, value) in values {
            if id.as_str() == "preset" {
                continue;
            }
            // Yaw keeps its accepted typed contract on the batch path: only
            // Float values reach the bridge (finite values then clamp like
            // the realtime path). Other float controls are unaffected.
            if id.as_str() == "head_yaw_deg" && !matches!(value, ParameterValue::Float(_)) {
                return Err("head_yaw_deg must be a float".to_string());
            }
            let idx = param_bridge::set_parameter(CF, &id, &value, |i, v| {
                Self::set_param_value_on(&mut candidate, i, v);
            })?;
            match idx {
                0 => mode_dirty = true,
                3 => mix_dirty = true,
                4 | 5 => bauer_filter_dirty = true,
                7 | 8 => mb_filters_dirty = true,
                9..=11 => mb_feed_dirty = true,
                13..=16 => autogain_dirty = true,
                // Do NOT update delay lines here — process_in_place owns delay line updates
                // via the yaw smoother, preventing the double-discontinuity bug.
                17 => yaw_dirty = true,
                _ => {}
            }
        }

        Self::validate_params(&candidate, self.sample_rate)?;
        self.params = candidate;
        if yaw_dirty {
            self.yaw_smoother.set_target(self.params.head_yaw_deg);
        }
        if mode_dirty {
            self.reset();
        }
        if mix_dirty {
            self.mix_smoother.set_target(self.params.mix);
        }
        if bauer_filter_dirty {
            self.transition_bauer_filter();
        }
        if mb_filters_dirty {
            self.update_mb_filters();
        }
        if mb_feed_dirty {
            self.update_mb_feed_cache();
        }
        if autogain_dirty {
            self.auto_gain.set_enabled(self.params.autogain_enabled);
            self.auto_gain
                .set_max_gain_db(self.params.autogain_max_gain_db);
            self.auto_gain
                .set_smoothing_ms(self.params.autogain_smoothing_ms);
            self.auto_gain
                .set_target_lufs(Some(self.params.autogain_target_lufs))?;
        }

        Ok(())
    }

    fn parametric_validate_parameter(
        &self,
        id: &ParameterId,
        value: &ParameterValue,
    ) -> PluginResult<()> {
        // Yaw keeps its accepted clamp contract: finite-only validation here,
        // range clamping in the setter. Strict cached-metadata validation
        // would reject out-of-range yaw instead of clamping it.
        if id.as_str() == "head_yaw_deg" {
            let yaw = value
                .as_float()
                .ok_or_else(|| "head_yaw_deg must be a float".to_string())?;
            if !yaw.is_finite() {
                return Err("head_yaw_deg must be finite".to_string());
            }
            return Ok(());
        }
        if let Some(param) = self.cached_parameters.iter().find(|p| &p.id == id) {
            param.validate(value).map_err(|e| format!("{id}: {e}"))
        } else {
            Err(format!("Unknown parameter: {id}"))
        }
    }

    fn parametric_set_parameter(
        &mut self,
        id: ParameterId,
        value: ParameterValue,
    ) -> PluginResult<()> {
        self.parametric_validate_parameter(&id, &value)?;
        let mut candidate = self.params.clone();
        let mut bauer_filter_dirty = false;
        let mut mb_filters_dirty = false;
        let mut mb_feed_dirty = false;
        let mut mix_dirty = false;
        let mut autogain_dirty = false;
        let mut mode_dirty = false;
        let mut yaw_dirty = false;

        if id.as_str() == "preset" {
            let index = value
                .as_int()
                .ok_or_else(|| "preset must be an integer".to_string())?;
            let preset = match index {
                0 => CrossfeedPreset::Default,
                1 => CrossfeedPreset::Cmoy,
                2 => CrossfeedPreset::Meier,
                3 => CrossfeedPreset::Mb,
                4 => CrossfeedPreset::Off,
                5 => CrossfeedPreset::Hrtf,
                _ => return Err(format!("invalid crossfeed preset index: {index}")),
            };
            let max_block_frames = candidate.max_block_frames;
            candidate = CrossfeedPluginParams::from_preset(preset);
            candidate.max_block_frames = max_block_frames;
            bauer_filter_dirty = true;
            mb_filters_dirty = true;
            mb_feed_dirty = true;
            mix_dirty = true;
            autogain_dirty = true;
            mode_dirty = true;
            yaw_dirty = true;
        } else {
            let index = param_bridge::set_parameter(CF, &id, &value, |i, v| {
                Self::set_param_value_on(&mut candidate, i, v);
            })?;
            match index {
                0 => mode_dirty = true,
                3 => mix_dirty = true,
                4 | 5 => bauer_filter_dirty = true,
                7 | 8 => mb_filters_dirty = true,
                9..=11 => mb_feed_dirty = true,
                13..=16 => autogain_dirty = true,
                17 => yaw_dirty = true,
                _ => {}
            }
        }

        Self::validate_params(&candidate, self.sample_rate)?;
        self.params = candidate;
        if yaw_dirty {
            self.yaw_smoother.set_target(self.params.head_yaw_deg);
        }
        if mode_dirty {
            self.reset();
        }
        if mix_dirty {
            self.mix_smoother.set_target(self.params.mix);
        }
        if bauer_filter_dirty {
            self.transition_bauer_filter();
        }
        if mb_filters_dirty {
            self.update_mb_filters();
        }
        if mb_feed_dirty {
            self.update_mb_feed_cache();
        }
        if autogain_dirty {
            self.auto_gain.set_enabled(self.params.autogain_enabled);
            self.auto_gain
                .set_max_gain_db(self.params.autogain_max_gain_db);
            self.auto_gain
                .set_smoothing_ms(self.params.autogain_smoothing_ms);
            self.auto_gain
                .set_target_lufs(Some(self.params.autogain_target_lufs))?;
        }
        Ok(())
    }

    fn initialize(&mut self, sr: f64) -> PluginResult<()> {
        Self::validate_params(&self.params, sr)?;
        self.sample_rate = sr;
        self.initialized = true;
        self.update_filters();
        self.mix_smoother = MixSmoother::new(self.params.mix, sr);
        self.yaw_smoother = Smoother::new(self.params.head_yaw_deg, 10.0, sr);
        let (itd_l, itd_r) =
            compute_differential_itd_ms(self.params.head_yaw_deg, self.params.itd_delay_ms);
        self.itd_delay_l = DelayLine::new(itd_l, sr);
        self.itd_delay_r = DelayLine::new(itd_r, sr);
        self.auto_gain
            .set_sample_rate(sr)
            .map_err(|e| e.clone())?;
        self.auto_gain.set_enabled(self.params.autogain_enabled);
        self.auto_gain_frames = 0;
        // Reconfiguration starts from zero state, identical to fresh
        // construction: rate-relative filter history, crossover banks, and
        // AutoGain gain/meter state from a previous rate are meaningless
        // here and must not leak into the new configuration. reset()
        // retains the coefficients just installed above.
        self.reset();
        Ok(())
    }

    fn reset(&mut self) {
        self.mix_smoother.reset(self.params.mix);
        self.yaw_smoother.reset(self.params.head_yaw_deg);
        self.itd_delay_l.reset();
        self.itd_delay_r.reset();
        self.bauer_shelf.reset();
        self.bauer_coefficients = self.bauer_shelf.coefficients();
        self.bauer_transition_target = self.bauer_coefficients;
        self.bauer_transition_remaining = 0;
        self.meier_lpf_l.reset();
        self.meier_lpf_r.reset();
        self.meier_allpass_l.reset();
        self.meier_allpass_r.reset();
        self.hrtf_shadow_l.reset();
        self.hrtf_shadow_r.reset();
        self.mb_low_l.reset();
        self.mb_high_l.reset();
        self.mb_low_r.reset();
        self.mb_high_r.reset();
        self.auto_gain.reset();
        self.auto_gain_frames = 0;
    }

    fn process_in_place(
        &mut self,
        buffer: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<usize> {
        if !self.initialized {
            return Err("crossfeed plugin must be initialized before processing".to_string());
        }
        if context.sample_rate != self.sample_rate {
            return Err(format!(
                "callback sample rate {} does not match initialized sample rate {}",
                context.sample_rate, self.sample_rate
            ));
        }
        let expected_samples = context
            .num_frames
            .checked_mul(2)
            .ok_or_else(|| "stereo buffer length overflow".to_string())?;
        if buffer.len() != expected_samples {
            return Err(format!(
                "expected exactly {expected_samples} stereo samples for {} frames, got {}",
                context.num_frames,
                buffer.len()
            ));
        }
        if !self.params.enabled || self.params.mode == CrossfeedMode::Off {
            // Disabled/Off is an explicit reset-on-bypass contract.  Clear all
            // delay/filter/auto-gain history so re-entry cannot replay stale
            // state captured before the transition.
            self.reset();
            return Ok(context.num_frames);
        }
        enable_ftz_daz();
        let nf = context.num_frames;
        if nf > self.dry_l.len() {
            return Err(format!(
                "Block size {} exceeds pre-allocated capacity {}",
                nf,
                self.dry_l.len()
            ));
        }

        for sample in buffer.iter_mut() {
            if !sample.is_finite() {
                *sample = 0.0;
            }
        }

        if self.params.autogain_enabled {
            self.auto_gain_reference[..buffer.len()].copy_from_slice(buffer);
        }

        deinterleave_stereo(buffer, &mut self.dry_l[..nf], &mut self.dry_r[..nf]);

        match self.params.mode {
            CrossfeedMode::Bauer => self.process_bauer(nf),
            CrossfeedMode::Meier => self.process_meier(nf),
            CrossfeedMode::Mb => self.process_mb(nf),
            CrossfeedMode::Hrtf => self.process_hrtf(nf),
            CrossfeedMode::Off => {
                self.wet_l[..nf].copy_from_slice(&self.dry_l[..nf]);
                self.wet_r[..nf].copy_from_slice(&self.dry_r[..nf]);
            }
        }

        // Advance the one-pole mix clock once per sample so callback size
        // cannot change the trajectory or its first-sample convention.
        for i in 0..nf {
            let mix = self.mix_smoother.advance();
            if mix == 0.0 {
                // Preserve the sanitized dry sample's exact bits. Filters still
                // track input above, so re-entry uses current crossfeed history.
                continue;
            }
            if mix == 1.0 {
                self.dry_l[i] = self.wet_l[i];
                self.dry_r[i] = self.wet_r[i];
            } else {
                self.dry_l[i] = self.dry_l[i] * (1.0 - mix) + self.wet_l[i] * mix;
                self.dry_r[i] = self.dry_r[i] * (1.0 - mix) + self.wet_r[i] * mix;
            }
        }

        interleave_stereo(&self.dry_l[..nf], &self.dry_r[..nf], buffer);

        if self.params.autogain_enabled {
            // Keep raw DSP and the independent block mix ramp unchanged. Only
            // metering/compensation is segmented, on accepted base-rate frames.
            // Integer periods give exactly 10 Hz at conventional audio rates.
            let interval = (self.sample_rate as usize / 10).max(1);
            let mut offset = 0;
            while offset < nf {
                let frames = (nf - offset).min(interval - self.auto_gain_frames);
                let range = offset * 2..(offset + frames) * 2;
                let output = &mut buffer[range.clone()];
                self.auto_gain
                    .ingest_input(&self.auto_gain_reference[range])?;
                self.auto_gain.ingest_output(output)?;
                self.auto_gain.apply_compensation(output, frames);
                offset += frames;
                self.auto_gain_frames += frames;
                if self.auto_gain_frames == interval {
                    self.auto_gain_frames = 0;
                    // This interval's measurements affect only later audio.
                    self.auto_gain.refresh_input_measurement();
                    self.auto_gain.refresh_output_measurement();
                }
            }
        }

        Ok(nf)
    }
}

use super::misc::SMOOTHING_MS;
use super::stereo_imager_plugin_params::StereoImagerPluginParams;
use crate::params::PARAMS as SI;
use sotf_host::param_specs::find_by_key as pk;
use sotf_host::parameters::{Parameter, ParameterId, ParameterValue};
use sotf_host::parametric_in_place_plugin::ParametricInPlacePlugin;
use sotf_host::parametric_plugin::{ParameterSchema, ParameterSet};
use sotf_host::plugin::{
    PluginCompileMetadata, PluginCostClass, PluginDrainResult, PluginInfo, PluginResult,
    ProcessContext,
};
use sotf_host::simd::{enable_ftz_daz, flush_denormals_inplace};
use sotf_host::smoothing::Smoother;

const CROSSOVER_CONTROL_INTERVAL: usize = 16;
// Recursive crossover decay is intentionally truncated after one second.
const DRAIN_SECONDS: f64 = 1.0;
const MAX_DRAIN_FRAMES: usize = 256;
const DRAIN_STATE_FLOOR: f64 = 1e-12;

// Finish one-pole controls when f32 rounding prevents further progress. This
// keeps exact dry/unity targets reachable without a callback-level snap.
fn advance_control(smoother: &mut Smoother) -> f32 {
    let previous = smoother.current();
    let next = smoother.advance();
    if next == previous && next != smoother.target() {
        let target = smoother.target();
        smoother.reset(target);
        target
    } else {
        next
    }
}

// Bilinear one-pole lowpass in trapezoidal-integrator form. Its complementary
// highpass is input - lowpass, so the sum is identity rather than an allpass.
// f64 state avoids precision loss at low cutoffs and high sample rates.
pub(super) struct ComplementaryLowpass {
    frequency: f32,
    sample_rate: f64,
    coefficient: f64,
    state: f64,
}

impl ComplementaryLowpass {
    fn new(frequency: f32, sample_rate: impl Into<f64>) -> Self {
        let mut filter = Self {
            frequency,
            sample_rate: sample_rate.into(),
            coefficient: 0.0,
            state: 0.0,
        };
        filter.set_frequency(frequency);
        filter
    }

    pub(super) fn frequency(&self) -> f32 {
        self.frequency
    }

    fn set_frequency(&mut self, frequency: f32) {
        self.frequency = frequency;
        // Keep the one-pole design in its stable region when a host
        // activates below twice the stored cutoff; the stored frequency
        // (and frequency()) keep the host value.
        let effective = f64::from(frequency).min(self.sample_rate * 0.495);
        let g = (std::f64::consts::PI * effective / self.sample_rate).tan();
        self.coefficient = g / (1.0 + g);
    }

    fn process(&mut self, input: f32) -> f32 {
        let delta = (f64::from(input) - self.state) * self.coefficient;
        let low = self.state + delta;
        self.state = low + delta;
        low as f32
    }
}

pub struct StereoImagerPlugin {
    pub(super) channels: usize,
    pub(super) sample_rate: f64,

    // Parameters
    pub(super) width: f32,
    pub(super) low_mid_freq: f32,
    pub(super) mid_high_freq: f32,
    pub(super) low_width: f32,
    pub(super) mid_width: f32,
    pub(super) high_width: f32,
    pub(super) mono_bass: bool,
    pub(super) mix: f32,

    // Parallel lowpasses form complementary bands: L, U-L, and input-U.
    // Their sum is the original side signal with zero phase/latency change.
    pub(super) crossover_low: ComplementaryLowpass,
    pub(super) crossover_high: ComplementaryLowpass,

    // Smoothers for click-free parameter changes
    pub(super) width_smoother: Smoother,
    pub(super) low_mid_freq_smoother: Smoother,
    pub(super) mid_high_freq_smoother: Smoother,
    pub(super) low_width_smoother: Smoother,
    pub(super) mid_width_smoother: Smoother,
    pub(super) high_width_smoother: Smoother,
    pub(super) mono_bass_smoother: Smoother,
    pub(super) mix_smoother: Smoother,

    pub(super) crossover_control_phase: usize,
    has_input: bool,
    drain_remaining: Option<usize>,
    draining: bool,
    #[cfg(test)]
    pub(super) crossover_update_count: usize,

    pub(super) cached_parameters: Vec<Parameter>,
}

impl StereoImagerPlugin {
    fn crossover_is_quiet(&self) -> bool {
        self.crossover_low.state.abs() <= DRAIN_STATE_FLOOR
            && self.crossover_high.state.abs() <= DRAIN_STATE_FLOOR
    }

    pub fn try_new(channels: usize, params: StereoImagerPluginParams) -> PluginResult<Self> {
        if channels != 2 {
            return Err(format!(
                "Stereo Imager requires exactly 2 channels, got {channels}"
            ));
        }
        let values = [
            ("width", params.width, 0.0, 2.0),
            ("low_mid_freq", params.low_mid_freq, 20.0, 1000.0),
            ("mid_high_freq", params.mid_high_freq, 1000.0, 10000.0),
            ("low_width", params.low_width, 0.0, 2.0),
            ("mid_width", params.mid_width, 0.0, 2.0),
            ("high_width", params.high_width, 0.0, 2.0),
            ("mix", params.mix, 0.0, 1.0),
        ];
        for (name, value, min, max) in values {
            if !value.is_finite() || !(min..=max).contains(&value) {
                return Err(format!(
                    "{name} must be finite and in [{min}, {max}], got {value}"
                ));
            }
        }
        if params.low_mid_freq > params.mid_high_freq {
            return Err("low_mid_freq must not exceed mid_high_freq".into());
        }
        Ok(Self::new_validated(channels, params))
    }

    #[must_use]
    pub fn new(channels: usize, params: StereoImagerPluginParams) -> Self {
        Self::try_new(channels, params).expect("invalid Stereo Imager parameters")
    }

    fn new_validated(channels: usize, params: StereoImagerPluginParams) -> Self {
        let sr = 48000;
        let mut plugin = Self {
            channels,
            sample_rate: f64::from(sr),

            width: params.width,
            low_mid_freq: params.low_mid_freq,
            mid_high_freq: params.mid_high_freq,
            low_width: params.low_width,
            mid_width: params.mid_width,
            high_width: params.high_width,
            mono_bass: params.mono_bass,
            mix: params.mix,

            crossover_low: ComplementaryLowpass::new(params.low_mid_freq, sr),
            crossover_high: ComplementaryLowpass::new(params.mid_high_freq, sr),

            width_smoother: Smoother::new(params.width, SMOOTHING_MS, sr),
            low_mid_freq_smoother: Smoother::new(params.low_mid_freq, SMOOTHING_MS, sr),
            mid_high_freq_smoother: Smoother::new(params.mid_high_freq, SMOOTHING_MS, sr),
            low_width_smoother: Smoother::new(params.low_width, SMOOTHING_MS, sr),
            mid_width_smoother: Smoother::new(params.mid_width, SMOOTHING_MS, sr),
            high_width_smoother: Smoother::new(params.high_width, SMOOTHING_MS, sr),
            mono_bass_smoother: Smoother::new(
                if params.mono_bass { 0.0 } else { 1.0 },
                SMOOTHING_MS,
                sr,
            ),
            mix_smoother: Smoother::new(params.mix, SMOOTHING_MS, sr),

            crossover_control_phase: 0,
            has_input: false,
            drain_remaining: None,
            draining: false,
            #[cfg(test)]
            crossover_update_count: 0,

            cached_parameters: Vec::new(),
        };
        plugin.rebuild_cached_parameters();
        plugin
    }

    #[must_use]
    pub fn from_params(channels: usize, params: StereoImagerPluginParams) -> Self {
        Self::new(channels, params)
    }

    pub fn try_from_params(
        channels: usize,
        params: StereoImagerPluginParams,
    ) -> PluginResult<Self> {
        Self::try_new(channels, params)
    }

    /// Validate one automation value as a finite float inside `[min, max]`.
    /// Ranges mirror `try_new` so hostile automation can never poison a
    /// smoother target with NaN/inf/out-of-range data.
    fn check_finite_range(
        id: &ParameterId,
        value: &ParameterValue,
        min: f32,
        max: f32,
    ) -> PluginResult<f32> {
        let v = value
            .as_float()
            .ok_or_else(|| format!("{id} must be a float"))?;
        if !v.is_finite() || !(min..=max).contains(&v) {
            return Err(format!(
                "{id} must be finite and in [{min}, {max}], got {v}"
            ));
        }
        Ok(v)
    }

    pub(super) fn rebuild_cached_parameters(&mut self) {
        self.cached_parameters = vec![
            Parameter::new_float(
                "width",
                "Width",
                self.width,
                pk(SI, "width").min_f64() as f32,
                pk(SI, "width").max_f64() as f32,
            ),
            Parameter::new_float(
                "low_mid_freq",
                "Low-Mid Freq",
                self.low_mid_freq,
                pk(SI, "low_mid_freq").min_f64() as f32,
                pk(SI, "low_mid_freq").max_f64() as f32,
            ),
            Parameter::new_float(
                "mid_high_freq",
                "Mid-High Freq",
                self.mid_high_freq,
                pk(SI, "mid_high_freq").min_f64() as f32,
                pk(SI, "mid_high_freq").max_f64() as f32,
            ),
            Parameter::new_float(
                "low_width",
                "Low Width",
                self.low_width,
                pk(SI, "low_width").min_f64() as f32,
                pk(SI, "low_width").max_f64() as f32,
            ),
            Parameter::new_float(
                "mid_width",
                "Mid Width",
                self.mid_width,
                pk(SI, "mid_width").min_f64() as f32,
                pk(SI, "mid_width").max_f64() as f32,
            ),
            Parameter::new_float(
                "high_width",
                "High Width",
                self.high_width,
                pk(SI, "high_width").min_f64() as f32,
                pk(SI, "high_width").max_f64() as f32,
            ),
            Parameter::new_bool("mono_bass", "Mono Bass", self.mono_bass),
            Parameter::new_float(
                "mix",
                "Mix",
                self.mix,
                pk(SI, "mix").min_f64() as f32,
                pk(SI, "mix").max_f64() as f32,
            ),
        ];
    }
    fn apply_value_refs<'a>(
        &mut self,
        values: impl Iterator<Item = (&'a ParameterId, &'a ParameterValue)> + Clone,
    ) -> PluginResult<()> {
        // Phase 1: validate the whole set before touching any DSP state, so
        // a rejected automation event leaves fields, smoother targets, and
        // the cached schema exactly as they were. Prospective crossover
        // frequencies are checked jointly to preserve low < mid ordering
        // even when both arrive in one set.
        let mut width: Option<f32> = None;
        let mut low_mid_freq: Option<f32> = None;
        let mut mid_high_freq: Option<f32> = None;
        let mut low_width: Option<f32> = None;
        let mut mid_width: Option<f32> = None;
        let mut high_width: Option<f32> = None;
        let mut mono_bass: Option<bool> = None;
        let mut mix: Option<f32> = None;
        for (id, value) in values.clone() {
            match id.as_str() {
                "width" => width = Some(Self::check_finite_range(id, value, 0.0, 2.0)?),
                "low_mid_freq" => {
                    low_mid_freq = Some(Self::check_finite_range(id, value, 20.0, 1000.0)?);
                }
                "mid_high_freq" => {
                    mid_high_freq = Some(Self::check_finite_range(id, value, 1000.0, 10000.0)?);
                }
                "low_width" => low_width = Some(Self::check_finite_range(id, value, 0.0, 2.0)?),
                "mid_width" => mid_width = Some(Self::check_finite_range(id, value, 0.0, 2.0)?),
                "high_width" => {
                    high_width = Some(Self::check_finite_range(id, value, 0.0, 2.0)?);
                }
                "mono_bass" => {
                    mono_bass = Some(
                        value
                            .as_bool()
                            .ok_or_else(|| format!("{id} must be a bool"))?,
                    );
                }
                "mix" => mix = Some(Self::check_finite_range(id, value, 0.0, 1.0)?),
                _ => return Err(format!("Unknown parameter: {id}")),
            }
        }
        if low_mid_freq.unwrap_or(self.low_mid_freq) > mid_high_freq.unwrap_or(self.mid_high_freq)
        {
            return Err("low_mid_freq must not exceed mid_high_freq".into());
        }
        // mid_high_freq above Nyquist clamps inside ComplementaryLowpass;
        // the stored value survives a return to a higher rate.

        // Phase 2: commit. Every value above already passed validation.
        if let Some(v) = width {
            self.width = v;
            self.width_smoother.set_target(v);
        }
        if let Some(v) = low_mid_freq {
            self.low_mid_freq = v;
            self.low_mid_freq_smoother.set_target(v);
        }
        if let Some(v) = mid_high_freq {
            self.mid_high_freq = v;
            self.mid_high_freq_smoother.set_target(v);
        }
        if let Some(v) = low_width {
            self.low_width = v;
            self.low_width_smoother.set_target(v);
        }
        if let Some(v) = mid_width {
            self.mid_width = v;
            self.mid_width_smoother.set_target(v);
        }
        if let Some(v) = high_width {
            self.high_width = v;
            self.high_width_smoother.set_target(v);
        }
        if let Some(v) = mono_bass {
            self.mono_bass = v;
            self.mono_bass_smoother
                .set_target(if v { 0.0 } else { 1.0 });
        }
        if let Some(v) = mix {
            self.mix = v;
            self.mix_smoother.set_target(v);
        }
        // Keep the cached parameter list in sync with the live state.
        for (id, value) in values {
            if let Some(p) = self.cached_parameters.iter_mut().find(|p| &p.id == id) {
                p.default_value = value.clone();
            }
        }
        Ok(())
    }
}

impl ParametricInPlacePlugin for StereoImagerPlugin {
    fn info(&self) -> PluginInfo {
        PluginInfo::new("StereoImager", env!("CARGO_PKG_VERSION"), "SotF")
            .with_description("Multi-band M/S stereo width control")
    }

    fn cost_class(&self) -> PluginCostClass {
        PluginCostClass::Iir
    }

    fn compile_metadata(&self) -> PluginCompileMetadata {
        PluginCompileMetadata::linear_transform(PluginCostClass::Iir, None, 0, true, true, false)
    }

    fn channels(&self) -> usize {
        self.channels
    }

    fn parametric_validate_parameter(
        &self,
        id: &ParameterId,
        value: &ParameterValue,
    ) -> PluginResult<()> {
        let parameter = self
            .cached_parameters
            .iter()
            .find(|parameter| &parameter.id == id)
            .ok_or_else(|| format!("Unknown parameter: {id}"))?;
        parameter
            .validate(value)
            .map_err(|error| format!("{id}: {error}"))
    }

    fn parametric_set_parameter(
        &mut self,
        id: ParameterId,
        value: ParameterValue,
    ) -> PluginResult<()> {
        self.parametric_validate_parameter(&id, &value)?;
        self.apply_value_refs(std::iter::once((&id, &value)))
    }

    fn parameter_schema(&self) -> ParameterSchema {
        self.cached_parameters.clone()
    }

    fn parametric_get_parameter(&self, id: &ParameterId) -> Option<ParameterValue> {
        self.cached_parameters
            .iter()
            .find(|parameter| &parameter.id == id)
            .map(|parameter| parameter.default_value.clone())
    }

    fn current_values(&self) -> ParameterSet {
        let mut values = ParameterSet::new();
        for param in &self.cached_parameters {
            values.insert(param.id.clone(), param.default_value.clone());
        }
        values
    }

    fn apply_values(&mut self, values: ParameterSet) -> PluginResult<()> {
        self.apply_value_refs(values.iter())
    }

    fn initialize(&mut self, sample_rate: f64) -> PluginResult<()> {
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err("sample rate must be finite and positive".into());
        }
        self.sample_rate = sample_rate;

        // Reinitialize crossovers at the correct sample rate
        self.crossover_low = ComplementaryLowpass::new(self.low_mid_freq, sample_rate);
        self.crossover_high = ComplementaryLowpass::new(self.mid_high_freq, sample_rate);

        // Reset smoothers at the new sample rate
        self.width_smoother = Smoother::new(self.width, SMOOTHING_MS, sample_rate);
        self.low_mid_freq_smoother = Smoother::new(self.low_mid_freq, SMOOTHING_MS, sample_rate);
        self.mid_high_freq_smoother = Smoother::new(self.mid_high_freq, SMOOTHING_MS, sample_rate);
        self.low_width_smoother = Smoother::new(self.low_width, SMOOTHING_MS, sample_rate);
        self.mid_width_smoother = Smoother::new(self.mid_width, SMOOTHING_MS, sample_rate);
        self.high_width_smoother = Smoother::new(self.high_width, SMOOTHING_MS, sample_rate);
        self.mono_bass_smoother = Smoother::new(
            if self.mono_bass { 0.0 } else { 1.0 },
            SMOOTHING_MS,
            sample_rate,
        );
        self.mix_smoother = Smoother::new(self.mix, SMOOTHING_MS, sample_rate);
        self.crossover_control_phase = 0;
        self.has_input = false;
        self.drain_remaining = None;
        self.draining = false;
        #[cfg(test)]
        {
            self.crossover_update_count = 0;
        }

        Ok(())
    }

    fn reset(&mut self) {
        self.crossover_low = ComplementaryLowpass::new(self.low_mid_freq, self.sample_rate);
        self.crossover_high = ComplementaryLowpass::new(self.mid_high_freq, self.sample_rate);
        // Snap all smoothers to their current target values so a reset
        // during a parameter transition does not resume the ramp.
        self.width_smoother.reset(self.width);
        self.low_mid_freq_smoother.reset(self.low_mid_freq);
        self.mid_high_freq_smoother.reset(self.mid_high_freq);
        self.low_width_smoother.reset(self.low_width);
        self.mid_width_smoother.reset(self.mid_width);
        self.high_width_smoother.reset(self.high_width);
        self.mono_bass_smoother
            .reset(if self.mono_bass { 0.0 } else { 1.0 });
        self.mix_smoother.reset(self.mix);
        self.crossover_control_phase = 0;
        self.has_input = false;
        self.drain_remaining = None;
        self.draining = false;
    }

    fn process_in_place(
        &mut self,
        buffer: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<usize> {
        if context.sample_rate != self.sample_rate {
            return Err("Stereo Imager callback must match the prepared sample rate".into());
        }
        if context.num_frames > 0 && self.drain_remaining.is_some() && !self.draining {
            return Err("reset Stereo Imager before processing after drain".into());
        }
        enable_ftz_daz();

        let nf = context.num_frames;
        let required = nf
            .checked_mul(2)
            .ok_or_else(|| "Stereo Imager frame count overflow".to_string())?;
        if buffer.len() != required {
            return Err(format!(
                "Stereo Imager buffer size mismatch: expected {required}, got {}",
                buffer.len()
            ));
        }
        self.has_input |= nf > 0 && !self.draining;
        // Even transparent samples clock filters and controls. Route selection
        // follows each advanced sample, so settling never depends on callbacks.
        for frame in 0..nf {
            let idx = frame * 2;
            let l = if buffer[idx].is_finite() {
                buffer[idx]
            } else {
                0.0
            };
            let r = if buffer[idx + 1].is_finite() {
                buffer[idx + 1]
            } else {
                0.0
            };
            buffer[idx] = l;
            buffer[idx + 1] = r;

            // M/S encode
            let mid = f32::midpoint(l, r);
            let side = (l - r) * 0.5;

            // Advance targets at audio rate, but redesign crossover coefficients at a
            // bounded control rate. This retains time-based smoothing without doing
            // trigonometric filter design for every sample.
            let low_mid_freq = advance_control(&mut self.low_mid_freq_smoother);
            let mid_high_freq = advance_control(&mut self.mid_high_freq_smoother);
            if self.crossover_control_phase == 0 {
                if (self.crossover_low.frequency() - low_mid_freq).abs() > f32::EPSILON {
                    self.crossover_low.set_frequency(low_mid_freq);
                    #[cfg(test)]
                    {
                        self.crossover_update_count += 1;
                    }
                }
                if (self.crossover_high.frequency() - mid_high_freq).abs() > f32::EPSILON {
                    self.crossover_high.set_frequency(mid_high_freq);
                    #[cfg(test)]
                    {
                        self.crossover_update_count += 1;
                    }
                }
            }
            self.crossover_control_phase =
                (self.crossover_control_phase + 1) % CROSSOVER_CONTROL_INTERVAL;

            let side_low = self.crossover_low.process(side);
            let side_upper_low = self.crossover_high.process(side);

            // Advance smoothers (per-sample)
            let gw = advance_control(&mut self.width_smoother);
            let lw = advance_control(&mut self.low_width_smoother);
            let mw = advance_control(&mut self.mid_width_smoother);
            let hw = advance_control(&mut self.high_width_smoother);
            let low_side_enable = advance_control(&mut self.mono_bass_smoother);

            // Weighted sum of the complementary bands L, U-L, and S-U.
            // This expanded form makes neutral widths exactly transparent and
            // all-zero band widths exactly mono, including crossover frequencies.
            let total_mid = mid;
            let total_side = gw
                * (side * hw + side_low * (lw * low_side_enable - mw) + side_upper_low * (mw - hw));

            // M/S decode
            let wet_l = total_mid + total_side;
            let wet_r = total_mid - total_side;

            // Dry/wet mix
            let m = advance_control(&mut self.mix_smoother);
            let transparent_widths =
                gw == 1.0 && lw == 1.0 && mw == 1.0 && hw == 1.0 && low_side_enable == 1.0;
            if m == 0.0 || transparent_widths {
                continue; // Preserve exact input bits on transparent routes.
            }
            if m == 1.0 {
                buffer[idx] = wet_l;
                buffer[idx + 1] = wet_r;
            } else {
                buffer[idx] = l + (wet_l - l) * m;
                buffer[idx + 1] = r + (wet_r - r) * m;
            }
            // Do not flush neighboring transparent samples: preserving their
            // bits must also be independent of where a callback ends.
            flush_denormals_inplace(&mut buffer[idx..idx + 2]);
        }
        Ok(nf)
    }

    fn drain_output_frames_max(&self) -> usize {
        MAX_DRAIN_FRAMES
    }

    fn drain_cutoff_frames(&self) -> Option<u64> {
        Some((self.sample_rate * DRAIN_SECONDS).ceil() as u64)
    }

    fn guarantees_identity_frame_geometry(&self) -> bool {
        true
    }

    fn drain_call_bound(&self) -> Option<std::num::NonZeroU64> {
        let remaining = if self.has_input && !self.crossover_is_quiet() {
            self.drain_remaining
                .unwrap_or((self.sample_rate * DRAIN_SECONDS).ceil() as usize)
        } else {
            0
        };
        std::num::NonZeroU64::new(remaining.div_ceil(MAX_DRAIN_FRAMES).max(1) as u64)
    }

    fn drain(
        &mut self,
        output: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<PluginDrainResult> {
        if context.sample_rate != self.sample_rate || !output.len().is_multiple_of(2) {
            return Err("Stereo Imager drain requires the prepared rate and stereo frames".into());
        }
        if !self.has_input || self.drain_remaining == Some(0) || self.crossover_is_quiet() {
            self.drain_remaining = Some(0);
            return Ok(PluginDrainResult::COMPLETE);
        }
        let remaining = self
            .drain_remaining
            .unwrap_or((self.sample_rate * DRAIN_SECONDS).ceil() as usize);
        let frames = (output.len() / 2).min(remaining).min(MAX_DRAIN_FRAMES);
        if frames == 0 {
            return Err("Stereo Imager drain needs an output frame".into());
        }
        output[..frames * 2].fill(0.0);
        let mut drain_context = *context;
        drain_context.num_frames = frames;
        self.draining = true;
        let result = self.process_in_place(&mut output[..frames * 2], &drain_context);
        self.draining = false;
        result?;
        let complete = remaining == frames || self.crossover_is_quiet();
        self.drain_remaining = Some(if complete { 0 } else { remaining - frames });
        Ok(PluginDrainResult {
            frames,
            complete,
        })
    }
}

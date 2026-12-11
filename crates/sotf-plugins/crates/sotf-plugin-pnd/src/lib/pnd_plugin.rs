use super::analysis::PndAnalyzer;
pub use super::config::PndPluginParams;
use super::consts::CORRECTION_STRENGTH_SMOOTH_MS;
use super::consts::PV_FFT_SIZE;
use super::consts::PV_HOP_SIZE;
use super::consts::PV_LATENCY_FRAMES;
use super::phase_vocoder::PhaseVocoder;
use super::types::PndData;
use crate::params::PARAMS as PD;
use sotf_host::analyzer::RealTimeCache;
use sotf_host::param_bridge::apply_spec_update_modes;
use sotf_host::param_specs::find_by_key as pk;
use sotf_host::parameters::{Parameter, ParameterId, ParameterImportance, ParameterValue};
use sotf_host::plugin::{
    Plugin, PluginCompileMetadata, PluginCostClass, PluginDrainResult, PluginInfo, PluginResult,
    ProcessContext, TailLength,
};
use std::any::Any;
use std::sync::Arc;

pub struct PndPlugin {
    // Configuration
    pub(super) channels: usize,
    pub(super) sample_rate: f64,

    // Components — one analyzer per channel for multi-channel analysis
    pub(super) analyzers: Vec<PndAnalyzer>,
    // State
    pub(super) current_ratio: f64,
    pub(super) last_drift_ratio: f64,
    pub(super) last_analysis_generation: u64,
    pub(super) reference_transition_pending: bool,

    // Scratch buffer for confidence-weighted channel consensus
    pub(super) channel_consensus_scratch: Vec<(f32, f32)>,

    // Parameters
    pub(super) param_correction_strength: ParameterId,
    pub(super) correction_strength: f32,
    pub(super) correction_strength_current: f32,
    pub(super) correction_strength_alpha: f32,

    pub(super) param_analysis_window_ms: ParameterId,
    pub(super) analysis_window_ms: f32,

    pub(super) param_drift_smoothing: ParameterId,
    pub(super) drift_smoothing: f32,

    pub(super) param_multi_channel_analysis: ParameterId,
    pub(super) multi_channel_analysis: bool,

    pub(super) param_confidence_threshold: ParameterId,
    pub(super) confidence_threshold: f32,

    pub(super) param_reference_frequency_hz: ParameterId,
    pub(super) reference_frequency_hz: f32,

    pub(super) param_formant_preservation: ParameterId,
    pub(super) formant_preservation: bool,

    pub(super) param_formant_strength: ParameterId,
    pub(super) formant_strength: f32,

    pub(super) vocoder: Option<PhaseVocoder>,

    pub(super) cache: RealTimeCache<PndData>,
    pub(super) cache_update_counter: usize,
    pub(super) cached_parameters: Vec<Parameter>,
    pub(super) initialized: bool,
    neural_pitch_config: Option<super::config::NeuralPitchConfig>,
    neural_pitch_used: bool,
    #[cfg(feature = "qa")]
    neural_decision_evidence: Option<NeuralPitchDecisionEvidence>,
    #[cfg(feature = "neural-pitch")]
    neural_pitch: Option<crate::neural_pitch::NeuralPitchAssistant>,
    #[cfg(feature = "neural-pitch-ort")]
    qa_ort_pitch: Option<crate::ort_pitch::OrtPitchConfig>,
    received_input: bool,
    input_phase: usize,
    drain_remaining: Option<usize>,
    drain_pitch: f32,
    drain_zeros: Vec<f32>,
}

/// Source evidence copied from the neural result selected at a control decision.
///
/// The source clocks restart on reset. Their difference measures source lag,
/// not wall-clock inference duration or time since worker publication. Distinct
/// end clocks identify distinct selected source windows within one reset epoch;
/// unselected or overwritten completed jobs are not counted.
#[cfg(feature = "qa")]
#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq)]
pub struct NeuralPitchDecisionEvidence {
    /// Exclusive end of the model's observed source window.
    pub observation_end_sample: u64,
    /// Exclusive source clock when this observation drove a control decision.
    pub decision_source_sample: u64,
    /// Entire causal source window, included in the admission age.
    pub window_samples: u64,
    /// Selected model fundamental before reference-ratio conversion.
    pub frequency_hz: f32,
    /// Selected model activation before the plugin's confidence threshold.
    pub confidence: f32,
}

/// Exact current control state for QA observation without the throttled UI cache.
#[cfg(feature = "qa")]
#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq)]
pub struct PitchDecisionSnapshot {
    /// Completed classical analysis hops driving control decisions.
    pub analysis_generation: u64,
    /// Last selected referenced pitch ratio, before drift smoothing.
    pub drift_ratio: f64,
    /// Smoothed inverse ratio, before correction-strength mixing.
    pub correction_ratio: f64,
    /// Whether the last decision used an accepted neural observation.
    ///
    /// Repeated snapshots do not imply distinct completed inference jobs.
    pub neural_pitch_used: bool,
    /// Prepared worker backend identity, independent of whether it was selected.
    pub neural_backend: Option<&'static str>,
    /// Evidence for the last neural-selected decision; absent for classical fallback.
    ///
    /// Repeated snapshots retain the same evidence until another control decision.
    pub neural_decision: Option<NeuralPitchDecisionEvidence>,
}

#[cfg(feature = "qa")]
impl PndPlugin {
    /// Copy the exact last decision and current control ratio without allocation.
    ///
    /// Evidence is captured at selection; this does not read a newer worker result.
    pub fn pitch_decision_snapshot(&self) -> PitchDecisionSnapshot {
        #[cfg(feature = "neural-pitch")]
        let neural_backend = self.neural_pitch.as_ref().map(|n| n.backend_name());
        #[cfg(not(feature = "neural-pitch"))]
        let neural_backend = None;
        PitchDecisionSnapshot {
            analysis_generation: self.last_analysis_generation,
            drift_ratio: self.last_drift_ratio,
            correction_ratio: self.current_ratio,
            neural_pitch_used: self.neural_pitch_used,
            neural_backend,
            neural_decision: self.neural_decision_evidence,
        }
    }
}

impl PndPlugin {
    /// Choose a QA alternative before initialization; existing presets remain Tract.
    ///
    /// # Errors
    /// Rejects changes after initialization or without an explicit neural model.
    #[cfg(feature = "neural-pitch-ort")]
    pub fn configure_qa_ort_pitch(
        &mut self,
        runtime: crate::ort_pitch::OrtPitchConfig,
    ) -> PluginResult<()> {
        if self.initialized || self.neural_pitch_config.is_none() {
            return Err("QA ORT pitch requires a neural model and an uninitialized plugin".into());
        }
        self.qa_ort_pitch = Some(runtime);
        Ok(())
    }

    #[must_use]
    pub fn new(channels: usize) -> Self {
        let mut p = Self {
            channels,
            sample_rate: 44_100.0, // Default, updated in initialize
            analyzers: Vec::new(),
            current_ratio: 1.0,
            last_drift_ratio: 1.0,
            last_analysis_generation: 0,
            reference_transition_pending: false,
            channel_consensus_scratch: vec![(1.0, 0.0); channels],

            param_correction_strength: ParameterId::from("correction_strength"),
            correction_strength: pk(PD, "correction_strength").default_f64() as f32,
            correction_strength_current: pk(PD, "correction_strength").default_f64() as f32,
            correction_strength_alpha: 0.0,

            param_analysis_window_ms: ParameterId::from("analysis_window_ms"),
            analysis_window_ms: pk(PD, "analysis_window_ms").default_f64() as f32,

            param_drift_smoothing: ParameterId::from("drift_smoothing"),
            drift_smoothing: pk(PD, "drift_smoothing").default_f64() as f32,

            param_multi_channel_analysis: ParameterId::from("multi_channel_analysis"),
            multi_channel_analysis: pk(PD, "multi_channel_analysis").default_bool(),

            param_confidence_threshold: ParameterId::from("confidence_threshold"),
            confidence_threshold: pk(PD, "confidence_threshold").default_f64() as f32,

            param_reference_frequency_hz: ParameterId::from("reference_frequency_hz"),
            reference_frequency_hz: pk(PD, "reference_frequency_hz").default_f64() as f32,

            param_formant_preservation: ParameterId::from("formant_preservation"),
            formant_preservation: pk(PD, "formant_preservation").default_bool(),

            param_formant_strength: ParameterId::from("formant_strength"),
            formant_strength: pk(PD, "formant_strength").default_f64() as f32,

            vocoder: None,

            cache: RealTimeCache::new_triplet(
                PndData::default(),
                PndData::default(),
                PndData::default(),
            ),
            cache_update_counter: 0,
            cached_parameters: Vec::new(),
            initialized: false,
            neural_pitch_config: None,
            neural_pitch_used: false,
            #[cfg(feature = "qa")]
            neural_decision_evidence: None,
            #[cfg(feature = "neural-pitch")]
            neural_pitch: None,
            #[cfg(feature = "neural-pitch-ort")]
            qa_ort_pitch: None,
            received_input: false,
            input_phase: 0,
            drain_remaining: None,
            drain_pitch: 1.0,
            drain_zeros: Vec::new(),
        };
        p.rebuild_cached_parameters();
        p
    }

    pub(super) fn rebuild_cached_parameters(&mut self) {
        self.cached_parameters = vec![
            Parameter::new_float(
                "correction_strength",
                "Correction Strength",
                self.correction_strength,
                pk(PD, "correction_strength").min_f64() as f32,
                pk(PD, "correction_strength").max_f64() as f32,
            )
            .with_group("Correction")
            .with_importance(ParameterImportance::Critical),
            Parameter::new_float(
                "analysis_window_ms",
                "Analysis Window (ms)",
                self.analysis_window_ms,
                pk(PD, "analysis_window_ms").min_f64() as f32,
                pk(PD, "analysis_window_ms").max_f64() as f32,
            )
            .with_group("Analysis")
            .with_importance(ParameterImportance::FineTuning),
            Parameter::new_float(
                "drift_smoothing",
                "Drift Smoothing",
                self.drift_smoothing,
                pk(PD, "drift_smoothing").min_f64() as f32,
                pk(PD, "drift_smoothing").max_f64() as f32,
            )
            .with_group("Correction")
            .with_importance(ParameterImportance::Useful),
            Parameter::new_bool(
                "multi_channel_analysis",
                "Multi-Channel Analysis",
                self.multi_channel_analysis,
            )
            .with_group("Analysis")
            .with_importance(ParameterImportance::Useful),
            Parameter::new_float(
                "confidence_threshold",
                "Confidence Threshold",
                self.confidence_threshold,
                pk(PD, "confidence_threshold").min_f64() as f32,
                pk(PD, "confidence_threshold").max_f64() as f32,
            )
            .with_group("Correction")
            .with_importance(ParameterImportance::Useful),
            Parameter::new_float(
                "reference_frequency_hz",
                "Reference Pitch",
                self.reference_frequency_hz,
                pk(PD, "reference_frequency_hz").min_f64() as f32,
                pk(PD, "reference_frequency_hz").max_f64() as f32,
            )
            .with_group("Correction")
            .with_importance(ParameterImportance::Useful),
            Parameter::new_bool(
                "formant_preservation",
                "Formant Preservation",
                self.formant_preservation,
            )
            .with_group("Correction")
            .with_importance(ParameterImportance::Useful),
            Parameter::new_float(
                "formant_strength",
                "Formant Strength",
                self.formant_strength,
                pk(PD, "formant_strength").min_f64() as f32,
                pk(PD, "formant_strength").max_f64() as f32,
            )
            .with_group("Correction")
            .with_importance(ParameterImportance::FineTuning),
        ];
        apply_spec_update_modes(&mut self.cached_parameters, PD);
    }

    /// Construct a plugin from serialized parameters after applying the same
    /// finite/range checks used by the live parameter schema.
    pub fn from_params(channels: usize, params: PndPluginParams) -> PluginResult<Self> {
        if channels == 0 {
            return Err("PND requires at least one channel".to_string());
        }
        for (name, value) in [
            ("correction_strength", params.correction_strength),
            ("analysis_window_ms", params.analysis_window_ms),
            ("drift_smoothing", params.drift_smoothing),
            ("confidence_threshold", params.confidence_threshold),
            ("reference_frequency_hz", params.reference_frequency_hz),
            ("formant_strength", params.formant_strength),
        ] {
            let spec = pk(PD, name);
            if !value.is_finite()
                || f64::from(value) < spec.min_f64()
                || f64::from(value) > spec.max_f64()
            {
                return Err(format!(
                    "Invalid PND parameter {name}={value}; expected a finite value in [{}, {}]",
                    spec.min_f64(),
                    spec.max_f64()
                ));
            }
        }

        let mut plugin = Self::new(channels);
        if let Some(config) = &params.neural_pitch {
            if config.source_channel >= channels || params.reference_frequency_hz <= 0.0 {
                return Err(
                    "Neural pitch requires an explicit reference and valid source channel".into(),
                );
            }
            #[cfg(not(feature = "neural-pitch"))]
            return Err("Neural pitch requires the neural-pitch build feature".into());
        }
        plugin.neural_pitch_config = params.neural_pitch;
        plugin.correction_strength = params.correction_strength;
        plugin.analysis_window_ms = params.analysis_window_ms;
        plugin.drift_smoothing = params.drift_smoothing;
        plugin.multi_channel_analysis = params.multi_channel_analysis;
        plugin.confidence_threshold = params.confidence_threshold;
        plugin.reference_frequency_hz = params.reference_frequency_hz;
        plugin.formant_preservation = params.formant_preservation;
        plugin.formant_strength = params.formant_strength;
        // `phase_vocoder` is a legacy serialized compatibility field. Both
        // historical values now migrate explicitly to the sole fixed-frame,
        // duration-preserving correction engine.
        let _legacy_phase_vocoder = params.phase_vocoder;
        plugin.rebuild_cached_parameters();
        Ok(plugin)
    }

    /// Convenience for compile-time/test configurations that are expected to
    /// be valid. Malformed state is never replaced with defaults.
    #[doc(hidden)]
    #[must_use]
    pub fn from_validated_params(channels: usize, params: PndPluginParams) -> Self {
        Self::from_params(channels, params).expect("PND parameters must be valid")
    }

    /// Compatibility alias for callers already using the explicit fallible name.
    pub fn try_from_params(channels: usize, params: PndPluginParams) -> PluginResult<Self> {
        Self::from_params(channels, params)
    }

    /// Phase vocoder processing path: uses STFT analysis/synthesis to shift pitch
    /// without changing duration. Optional formant-envelope transport is
    /// applied inside each preallocated phase-vocoder channel.
    pub(super) fn process_phase_vocoder(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
    ) -> Result<usize, String> {
        self.process_vocoder(input, output, context, None)
    }

    /// Continue synthesis at EOF without training estimators on synthetic input.
    fn process_vocoder(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
        fixed_ratio: Option<f32>,
    ) -> Result<usize, String> {
        let num_frames = context.num_frames;
        let nf = context.num_frames;

        let vocoder = self
            .vocoder
            .as_mut()
            .ok_or("Phase vocoder not initialized")?;

        if input.len() != num_frames * self.channels {
            return Err(format!(
                "Input size mismatch: expected {}, got {}",
                num_frames * self.channels,
                input.len()
            ));
        }
        if output.len() != num_frames * self.channels {
            return Err(format!(
                "Output size mismatch: expected {}, got {}",
                num_frames * self.channels,
                output.len()
            ));
        }
        let mut confidence = self.analyzers.first().map_or(0.0, PndAnalyzer::confidence);

        // Analysis and correction decisions advance on the same sample clock
        // as synthesis. This prevents a large callback from applying a decision
        // derived from its final samples to samples at the callback's start.
        for i in 0..num_frames {
            if fixed_ratio.is_none() {
                #[cfg(feature = "neural-pitch")]
                if let Some(neural) = &mut self.neural_pitch {
                    neural.push(input[i * self.channels + neural.source_channel()]);
                }
                let mut analysis_generation = self.last_analysis_generation;
                for ch in 0..self.analyzers.len().min(self.channels) {
                    let analyzer = &mut self.analyzers[ch];
                    let sample = input[i * self.channels + ch];
                    let previous_generation = analyzer.analysis_generation();
                    let temporal_drift = analyzer.analyze(std::slice::from_ref(&sample));
                    analysis_generation = analysis_generation.max(analyzer.analysis_generation());
                    if analyzer.analysis_generation() > previous_generation {
                        self.channel_consensus_scratch[ch] = if self.reference_frequency_hz > 0.0 {
                            analyzer.estimate_against_reference(self.reference_frequency_hz)
                        } else {
                            (temporal_drift, analyzer.confidence())
                        };
                    }
                }

                let elapsed_hops =
                    analysis_generation.saturating_sub(self.last_analysis_generation);
                if elapsed_hops > 0 {
                    self.last_analysis_generation = analysis_generation;
                    let observation = if self.analyzers.is_empty() {
                        (1.0, 0.0)
                    } else if self.multi_channel_analysis && self.analyzers.len() > 1 {
                        let n = self.analyzers.len().min(self.channels);
                        weighted_channel_consensus(
                            &mut self.channel_consensus_scratch[..n],
                            self.confidence_threshold,
                        )
                    } else {
                        self.channel_consensus_scratch[0]
                    };
                    #[cfg(feature = "neural-pitch")]
                    let observation = {
                        let neural = self
                            .neural_pitch
                            .as_ref()
                            .and_then(|n| n.accepted_estimate(self.reference_frequency_hz));
                        #[cfg(feature = "qa")]
                        {
                            self.neural_decision_evidence =
                                neural.map(|p| NeuralPitchDecisionEvidence {
                                    observation_end_sample: p.observation.end_sample,
                                    decision_source_sample: p.source_clock,
                                    window_samples: p.window_samples,
                                    frequency_hz: p.observation.frequency_hz,
                                    confidence: p.observation.confidence,
                                });
                        }
                        self.neural_pitch_used = neural.is_some();
                        neural
                            .map(|p| (p.ratio, p.observation.confidence))
                            .unwrap_or(observation)
                    };
                    let (drift_ratio, new_confidence) = observation;
                    confidence = new_confidence;
                    self.last_drift_ratio = f64::from(drift_ratio);

                    let target = if confidence >= self.confidence_threshold {
                        self.reference_transition_pending = false;
                        Some(1.0 / f64::from(drift_ratio))
                    } else if self.reference_frequency_hz > 0.0 || self.reference_transition_pending
                    {
                        Some(1.0)
                    } else {
                        None
                    };
                    if let Some(target) = target {
                        self.current_ratio = smooth_drift_ratio(
                            self.current_ratio,
                            target,
                            self.drift_smoothing,
                            elapsed_hops as usize * PV_HOP_SIZE,
                            self.sample_rate,
                        );
                    }
                }

                self.correction_strength_current += self.correction_strength_alpha
                    * (self.correction_strength - self.correction_strength_current);
            }
            let pitch_shift = fixed_ratio.unwrap_or_else(|| {
                (1.0 + (self.current_ratio - 1.0) * f64::from(self.correction_strength_current))
                    as f32
            });
            for ch in 0..self.channels {
                let pv = &mut vocoder.channels[ch];
                pv.input_buf[pv.input_fill] = input[i * self.channels + ch];
                pv.input_fill += 1;

                // When we have a full FFT frame, process a hop
                if pv.input_fill >= PV_FFT_SIZE {
                    let formant_strength = if self.formant_preservation {
                        self.formant_strength
                    } else {
                        0.0
                    };
                    pv.process_hop_with_formant_strength(pitch_shift, formant_strength);
                }
            }

            // Drain one frame of output per channel
            for ch in 0..self.channels {
                let pv = &mut vocoder.channels[ch];
                if pv.output_fill > 0 {
                    let accum_len = pv.output_accum.len();
                    let idx = pv.output_read % accum_len;
                    output[i * self.channels + ch] = pv.output_accum[idx];
                    pv.output_accum[idx] = 0.0;
                    pv.output_read += 1;
                    pv.output_fill -= 1;
                } else {
                    output[i * self.channels + ch] = 0.0;
                }
            }
        }

        // Update diagnostic cache (throttled)
        if fixed_ratio.is_none() {
            self.cache_update_counter += 1;
        }
        if fixed_ratio.is_none() && self.cache_update_counter >= 10 {
            self.cache_update_counter = 0;
            let drift = self.last_drift_ratio;
            let correction = self.current_ratio;
            // Aggregate analyzer diagnostics across the configured channels.
            let (matched_partials, total_peaks) = if self.analyzers.is_empty() {
                (0, 0)
            } else {
                let total_matched: usize =
                    self.analyzers.iter().map(super::analysis::PndAnalyzer::matched_partials).sum();
                let total_pk: usize = self.analyzers.iter().map(super::analysis::PndAnalyzer::total_peaks).sum();
                (total_matched, total_pk)
            };
            self.cache.update(|d| {
                d.drift_ratio = drift;
                d.correction_ratio = correction;
                d.confidence = confidence;
                d.matched_partials = matched_partials;
                d.total_peaks = total_peaks;
                d.neural_pitch_used = self.neural_pitch_used;
            });
        }

        Ok(nf)
    }

    pub(super) fn init_analyzers(&mut self) {
        let fft_size = 2048; // Good balance for freq resolution
        let num_analyzers = if self.multi_channel_analysis {
            self.channels
        } else {
            1
        };
        self.analyzers.clear();
        for _ in 0..num_analyzers {
            self.analyzers.push(PndAnalyzer::new(
                fft_size,
                self.sample_rate,
                self.analysis_window_ms,
            ));
        }
        self.channel_consensus_scratch
            .resize(num_analyzers.max(1), (1.0, 0.0));
    }
}

/// Apply a sample-clock-derived one-pole update. `time_seconds` is the time
/// constant, so callback partitioning cannot alter convergence speed.
pub(super) fn smooth_drift_ratio(
    current: f64,
    target: f64,
    time_seconds: f32,
    elapsed_frames: usize,
    sample_rate: f64,
) -> f64 {
    if elapsed_frames == 0 || !sample_rate.is_finite() || sample_rate <= 0.0 {
        return current;
    }
    let tau = f64::from(time_seconds.max(f32::MIN_POSITIVE));
    let elapsed = elapsed_frames as f64 / sample_rate;
    let alpha = 1.0 - (-elapsed / tau).exp();
    current + (target - current) * alpha
}

/// Combine channel observations without allowing silent or low-confidence
/// channels to outvote a reliable tonal channel. Observations are compacted
/// and sorted in the caller-owned scratch buffer, so this remains allocation
/// free in the processing callback.
pub(super) fn weighted_channel_consensus(
    observations: &mut [(f32, f32)],
    confidence_threshold: f32,
) -> (f32, f32) {
    let mut valid = 0;
    for index in 0..observations.len() {
        let (ratio, confidence) = observations[index];
        if ratio.is_finite()
            && ratio > 0.0
            && confidence.is_finite()
            && confidence >= confidence_threshold
        {
            observations[valid] = (ratio, confidence);
            valid += 1;
        }
    }

    if valid == 0 {
        return (1.0, 0.0);
    }

    // Channel order must not affect a shared correction decision.
    observations[..valid]
        .sort_unstable_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let total_weight: f32 = observations[..valid].iter().map(|(_, c)| *c).sum();
    if valid == 1 {
        return observations[0];
    }

    // A single shared clock/pitch correction must be supported by a coherent
    // channel cluster. Mutually contradictory high-confidence channels are not
    // averaged into a correction that no channel observed. A 0.4% relative
    // radius comfortably covers detector interpolation error while separating
    // musically different sources and opposite drift hypotheses.
    const CONSENSUS_RADIUS: f32 = 0.004;
    let mut best_center = observations[0].0;
    let mut best_weight = 0.0_f32;
    for &(center, _) in &observations[..valid] {
        let support = observations[..valid]
            .iter()
            .filter(|(ratio, _)| ((ratio / center) - 1.0).abs() <= CONSENSUS_RADIUS)
            .map(|(_, confidence)| *confidence)
            .sum::<f32>();
        let support_is_better = support > best_weight + f32::EPSILON;
        let support_is_tied = (support - best_weight).abs() <= f32::EPSILON;
        let center_is_safer = (center - 1.0).abs() < (best_center - 1.0).abs()
            || ((center - 1.0).abs() == (best_center - 1.0).abs() && center < best_center);
        if support_is_better || (support_is_tied && center_is_safer) {
            best_center = center;
            best_weight = support;
        }
    }

    let support_fraction = best_weight / total_weight.max(f32::MIN_POSITIVE);
    if support_fraction < 0.6 {
        return (1.0, 0.0);
    }

    let mut weighted_ratio = 0.0_f32;
    let mut members = 0usize;
    for &(ratio, confidence) in &observations[..valid] {
        if ((ratio / best_center) - 1.0).abs() <= CONSENSUS_RADIUS {
            weighted_ratio += ratio * confidence;
            members += 1;
        }
    }
    let ratio = weighted_ratio / best_weight.max(f32::MIN_POSITIVE);
    // Preserve the average confidence of the coherent observations while
    // reducing it by cluster impurity. The square-root penalty lets a clear
    // multi-channel majority remain authoritative at the default gate without
    // allowing an even split through (the split already fails above).
    let confidence = (best_weight / members.max(1) as f32) * support_fraction.sqrt();
    (ratio, confidence.clamp(0.0, 1.0))
}

impl Plugin for PndPlugin {
    fn info(&self) -> PluginInfo {
        PluginInfo::new("Pitch Drift Corrector", env!("CARGO_PKG_VERSION"), "SotF")
            .with_description("Referenced drift analysis and duration-preserving pitch correction")
    }

    fn input_channels(&self) -> usize {
        self.channels
    }

    fn output_channels(&self) -> usize {
        self.channels
    }

    fn compile_metadata(&self) -> PluginCompileMetadata {
        PluginCompileMetadata::nonlinear(PluginCostClass::Fft, None, self.latency_samples(), false)
    }

    fn parameters(&self) -> Vec<Parameter> {
        self.cached_parameters.clone()
    }

    fn set_parameter(&mut self, id: ParameterId, value: ParameterValue) -> PluginResult<()> {
        if self.drain_remaining.is_some() {
            // Snapshot restoration is a true no-op, including structural values.
            // Do not reset an analyzer or rebuild metadata after accepted EOF.
            if self.get_parameter(&id).as_ref() == Some(&value) {
                return Ok(());
            }
            return Err(
                "PND controls are frozen after EOF; reset before changing them".to_string(),
            );
        }
        self.validate_parameter(&id, &value)?;
        if id == self.param_correction_strength {
            let v = value
                .as_float()
                .unwrap_or(pk(PD, "correction_strength").default_f64() as f32);
            if v.is_finite() {
                self.correction_strength = v;
            }
        } else if id == self.param_analysis_window_ms {
            if self.initialized {
                return Err(
                    "analysis_window_ms is a structural setup parameter; rebuild the plugin"
                        .to_string(),
                );
            }
            let v = value
                .as_float()
                .unwrap_or(pk(PD, "analysis_window_ms").default_f64() as f32);
            if v.is_finite() {
                self.analysis_window_ms = v;
                for analyzer in &mut self.analyzers {
                    analyzer.update_analysis_window(self.analysis_window_ms);
                }
            }
        } else if id == self.param_drift_smoothing {
            let v = value
                .as_float()
                .unwrap_or(pk(PD, "drift_smoothing").default_f64() as f32);
            if v.is_finite() {
                self.drift_smoothing = v;
            }
        } else if id == self.param_multi_channel_analysis {
            if self.initialized {
                return Err(
                    "multi_channel_analysis is a structural setup parameter; rebuild the plugin"
                        .to_string(),
                );
            }
            let v = value
                .as_bool()
                .unwrap_or(pk(PD, "multi_channel_analysis").default_bool());
            self.multi_channel_analysis = v;
            // Re-create analyzers with new channel count
            self.init_analyzers();
        } else if id == self.param_confidence_threshold {
            let v = value
                .as_float()
                .unwrap_or(pk(PD, "confidence_threshold").default_f64() as f32);
            if v.is_finite() {
                self.confidence_threshold = v;
            }
        } else if id == self.param_reference_frequency_hz {
            let v = value
                .as_float()
                .unwrap_or(pk(PD, "reference_frequency_hz").default_f64() as f32);
            if self.initialized && v > 0.0 && v >= self.sample_rate as f32 * 0.5 {
                return Err(format!(
                    "reference_frequency_hz must be below Nyquist ({:.1} Hz)",
                    self.sample_rate as f32 * 0.5
                ));
            }
            if v != self.reference_frequency_hz {
                self.reference_frequency_hz = v;
                for analyzer in &mut self.analyzers {
                    analyzer.reset();
                }
                self.last_analysis_generation = 0;
                self.last_drift_ratio = 1.0;
                self.reference_transition_pending = true;
                #[cfg(feature = "neural-pitch")]
                if let Some(neural) = &mut self.neural_pitch {
                    neural.reset();
                }
            }
        } else if id == self.param_formant_preservation {
            if self.initialized {
                return Err(
                    "formant_preservation is a structural setup parameter; rebuild the plugin"
                        .to_string(),
                );
            }
            self.formant_preservation = value
                .as_bool()
                .unwrap_or(pk(PD, "formant_preservation").default_bool());
        } else if id == self.param_formant_strength {
            if self.initialized {
                return Err(
                    "formant_strength is a structural setup parameter; rebuild the plugin"
                        .to_string(),
                );
            }
            let v = value
                .as_float()
                .unwrap_or(pk(PD, "formant_strength").default_f64() as f32);
            if v.is_finite() {
                self.formant_strength = v;
            }
        }
        self.rebuild_cached_parameters();
        Ok(())
    }

    fn get_parameter(&self, id: &ParameterId) -> Option<ParameterValue> {
        if id == &self.param_correction_strength {
            Some(ParameterValue::Float(self.correction_strength))
        } else if id == &self.param_analysis_window_ms {
            Some(ParameterValue::Float(self.analysis_window_ms))
        } else if id == &self.param_drift_smoothing {
            Some(ParameterValue::Float(self.drift_smoothing))
        } else if id == &self.param_multi_channel_analysis {
            Some(ParameterValue::Bool(self.multi_channel_analysis))
        } else if id == &self.param_confidence_threshold {
            Some(ParameterValue::Float(self.confidence_threshold))
        } else if id == &self.param_reference_frequency_hz {
            Some(ParameterValue::Float(self.reference_frequency_hz))
        } else if id == &self.param_formant_preservation {
            Some(ParameterValue::Bool(self.formant_preservation))
        } else if id == &self.param_formant_strength {
            Some(ParameterValue::Float(self.formant_strength))
        } else {
            None
        }
    }

    fn initialize(&mut self, sample_rate: f64) -> PluginResult<()> {
        if self.channels == 0 {
            return Err("PND requires at least one channel".to_string());
        }
        let drain_samples = PV_HOP_SIZE
            .checked_mul(self.channels)
            .ok_or_else(|| "PND drain sample count overflow".to_string())?;
        if !sample_rate.is_finite() || sample_rate <= 0.0 {
            return Err("PND sample rate must be finite and positive".to_string());
        }
        if self.reference_frequency_hz > 0.0
            && self.reference_frequency_hz >= sample_rate as f32 * 0.5
        {
            return Err(format!(
                "reference_frequency_hz must be below Nyquist ({:.1} Hz)",
                sample_rate as f32 * 0.5
            ));
        }
        // Model loading and worker construction are transactional control work.
        // A failed new model/rate leaves existing synthesis and inference intact.
        #[cfg(feature = "neural-pitch")]
        let neural_pitch = self
            .neural_pitch_config
            .as_ref()
            .map(|config| {
                #[cfg(feature = "neural-pitch-ort")]
                if let Some(runtime) = &self.qa_ort_pitch {
                    return crate::neural_pitch::NeuralPitchAssistant::new_ort(
                        config.clone(),
                        sample_rate,
                        runtime,
                    );
                }
                crate::neural_pitch::NeuralPitchAssistant::new(config.clone(), sample_rate)
            })
            .transpose()?;
        self.sample_rate = sample_rate;
        #[cfg(feature = "neural-pitch")]
        {
            self.neural_pitch = neural_pitch;
        }
        self.last_analysis_generation = 0;
        self.reference_transition_pending = false;
        self.init_analyzers();

        let smoothing_frames =
            (sample_rate as f32 * CORRECTION_STRENGTH_SMOOTH_MS / 1000.0).max(1.0);
        self.correction_strength_alpha = 1.0 - (-1.0 / smoothing_frames).exp();
        self.correction_strength_current = self.correction_strength;
        self.vocoder = Some(PhaseVocoder::new(self.channels));
        self.drain_zeros = vec![0.0; drain_samples];

        self.initialized = true;
        self.reset();

        Ok(())
    }

    fn process(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        context: &ProcessContext,
    ) -> Result<usize, String> {
        let num_frames = context.num_frames;
        if num_frames == 0 {
            return Ok(0);
        }
        if self.drain_remaining.is_some() {
            return Err("PND input is frozen after EOF; reset before processing".to_string());
        }
        let total_input_samples = num_frames
            .checked_mul(self.channels)
            .ok_or_else(|| "Frame/channel count overflow".to_string())?;

        if input.len() != total_input_samples {
            return Err(format!(
                "Input size mismatch: expected {}, got {}",
                total_input_samples,
                input.len()
            ));
        }
        if output.len() != total_input_samples {
            return Err(format!(
                "Output size mismatch: expected {}, got {}",
                total_input_samples,
                output.len()
            ));
        }
        if context.sample_rate != self.sample_rate {
            return Err(format!(
                "Process context sample rate {} does not match initialized sample rate {}",
                context.sample_rate, self.sample_rate
            ));
        }
        // Keep every fallible validation ahead of analyzer/vocoder mutation.
        // Once this gate succeeds the prepared DSP path is infallible, so a
        // rejected callback can be repaired and retried without losing clock,
        // FFT, phase, or diagnostic state.
        if input.iter().any(|sample| !sample.is_finite()) {
            return Err("PND input contains a non-finite sample".to_string());
        }

        let frames = self.process_phase_vocoder(input, output, context)?;
        self.received_input = true;
        self.input_phase = (self.input_phase + frames % PV_HOP_SIZE) % PV_HOP_SIZE;
        Ok(frames)
    }

    fn drain_output_frames_max(&self) -> usize {
        PV_HOP_SIZE
    }

    fn drain_call_bound(&self) -> Option<std::num::NonZeroU64> {
        if !self.initialized {
            return None;
        }
        let remaining = if self.received_input {
            self.drain_remaining.unwrap_or_else(|| {
                PV_LATENCY_FRAMES
                    + (PV_FFT_SIZE - PV_HOP_SIZE)
                    + (PV_HOP_SIZE - self.input_phase) % PV_HOP_SIZE
            })
        } else {
            0
        };
        std::num::NonZeroU64::new(remaining.div_ceil(PV_HOP_SIZE).max(1) as u64)
    }

    fn drain(
        &mut self,
        output: &mut [f32],
        context: &ProcessContext,
    ) -> PluginResult<PluginDrainResult> {
        if !self.initialized || self.channels == 0 {
            return Err("PND must be initialized before drain".to_string());
        }
        if context.sample_rate != self.sample_rate || !output.len().is_multiple_of(self.channels) {
            return Err(
                "PND drain requires the initialized rate and whole output frames".to_string(),
            );
        }
        if !self.received_input || self.drain_remaining == Some(0) {
            return Ok(PluginDrainResult::COMPLETE);
        }
        let capacity = output.len() / self.channels;
        if capacity == 0 {
            return Err(
                "PND drain requires positive output capacity while audio remains".to_string(),
            );
        }
        let remaining = self.drain_remaining.unwrap_or_else(|| {
            // Last occupied analysis origin is floor((S-1)/H)*H. Its N-sample
            // synthesis ends at D + origin + N, preserving the existing D=N-1.
            PV_LATENCY_FRAMES
                + (PV_FFT_SIZE - PV_HOP_SIZE)
                + (PV_HOP_SIZE - self.input_phase) % PV_HOP_SIZE
        });
        if self.drain_remaining.is_none() {
            self.drain_pitch = (1.0
                + (self.current_ratio - 1.0) * f64::from(self.correction_strength_current))
                as f32;
        }
        let frames = capacity.min(PV_HOP_SIZE).min(remaining);
        let samples = frames * self.channels;
        let zeros = std::mem::take(&mut self.drain_zeros);
        let mut drain_context = *context;
        drain_context.num_frames = frames;
        let result = self.process_vocoder(
            &zeros[..samples],
            &mut output[..samples],
            &drain_context,
            Some(self.drain_pitch),
        );
        self.drain_zeros = zeros;
        result?;
        self.drain_remaining = Some(remaining - frames);
        Ok(PluginDrainResult {
            frames,
            complete: remaining == frames,
        })
    }

    fn tail_length(&self) -> TailLength {
        if self.initialized {
            // Maximum of D + (N-H) + hop padding over all source phases.
            TailLength::Finite((PV_LATENCY_FRAMES + PV_FFT_SIZE - 1) as u64)
        } else {
            TailLength::Unknown
        }
    }

    fn reset(&mut self) {
        #[cfg(feature = "neural-pitch")]
        if let Some(neural) = &mut self.neural_pitch {
            neural.reset();
        }
        self.received_input = false;
        self.neural_pitch_used = false;
        #[cfg(feature = "qa")]
        {
            self.neural_decision_evidence = None;
        }
        self.input_phase = 0;
        self.drain_remaining = None;
        self.drain_pitch = 1.0;
        self.drain_zeros.fill(0.0);
        self.channel_consensus_scratch.fill((1.0, 0.0));
        for analyzer in &mut self.analyzers {
            analyzer.reset();
        }
        self.current_ratio = 1.0;
        self.last_drift_ratio = 1.0;
        self.last_analysis_generation = 0;
        self.reference_transition_pending = false;
        self.correction_strength_current = self.correction_strength;
        self.cache_update_counter = 0;
        self.cache.update(|data| *data = PndData::default());
        if let Some(v) = &mut self.vocoder {
            v.reset();
        }
    }

    fn latency_samples(&self) -> usize {
        PV_LATENCY_FRAMES
    }

    fn get_data(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        Some(self.cache.load() as Arc<dyn Any + Send + Sync>)
    }
}

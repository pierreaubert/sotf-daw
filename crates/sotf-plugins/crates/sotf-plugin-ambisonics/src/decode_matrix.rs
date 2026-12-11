// ============================================================================
// Ambisonics Decode Matrix Builders
// ============================================================================
//
// The legacy mode-matching path uses a directly regularized pseudoinverse of
// the physical speaker spherical-harmonic matrix.  The AllRAD path first
// decodes to a deterministic virtual sphere and then remaps every virtual
// speaker to the physical layout with setup-time VBAP.  Both paths produce a
// fixed matrix, so process() has identical realtime behavior.

// Rust guideline compliant 2026-02-21

use crate::custom_layout::CustomLayout;
use crate::spherical_harmonics::{self, channel_count, deg_to_rad, spherical_harmonics_vector};
use nalgebra::DMatrix;
use serde::{Deserialize, Serialize};
use sotf_host::speaker_config::SpeakerConfig;

/// Decode matrix: maps Ambisonics channels to speaker feeds.
/// Stored as row-major: `matrix[speaker * ambi_channels + acn]`
#[derive(Debug, Clone)]
pub struct DecodeMatrix {
    /// Number of Ambisonics input channels: (order+1)²
    pub ambi_channels: usize,
    /// Number of output speakers
    pub speaker_count: usize,
    /// Row-major decode matrix [`speaker_count` × `ambi_channels`]
    pub matrix: Vec<f32>,
    /// max-rE weights per ACN channel (applied to matrix columns)
    pub max_re_weights: Vec<f32>,
    /// Algorithm used to construct this matrix.
    pub algorithm: DecodeAlgorithm,
    /// Number of virtual speakers used by `AllRAD`, or zero for mode matching.
    pub virtual_speaker_count: usize,
    quality: DecodeQuality,
}

/// Decoder construction algorithm.  The enum is deliberately kept in the
/// matrix metadata so QA can distinguish a true virtual-speaker decode from
/// the compatible legacy direct solve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeAlgorithm {
    ModeMatching,
    AllRad,
}

/// Deterministic virtual-sphere size used for each supported HOA order.
/// The grid is a Fibonacci sphere, which has no pole singularity and provides
/// full-sphere coverage for VBAP remapping.
pub const ALLRAD_VIRTUAL_SPEAKERS: &[usize] = &[0, 64, 96, 128, 256, 384, 512, 512];

/// Serializable decoder snapshot for layout/decoder export (R2).
///
/// Captures the composed coefficient matrix with its construction metadata so
/// a decoder can be archived, diffed or compared without rebuilding it from
/// speaker geometry. Exported by [`DecodeMatrix::export`].
///
/// Archival/comparison-only: there is deliberately no import path that
/// rebuilds a live [`DecodeMatrix`] from a snapshot. Decoders are always
/// reconstructed from validated speaker geometry through `build`,
/// `build_allrad`, `build_for_custom` or `build_allrad_for_custom`, so the
/// regularized solve, quality diagnostics and peak-gain bound are
/// re-verified on every load. Never reinterpret a snapshot as a live
/// decoder without rebuilding it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecoderExport {
    /// Construction algorithm: `"mode_matching"` or `"allrad"`.
    pub algorithm: String,
    /// Ambisonics input channels: (order+1) squared.
    pub ambi_channels: usize,
    /// Output speaker channels including silent LFE rows.
    pub speaker_count: usize,
    /// Virtual speakers used by `AllRAD`, or zero for mode matching.
    pub virtual_speaker_count: usize,
    /// Row-major coefficient matrix [`speaker_count` x `ambi_channels`].
    pub matrix: Vec<f32>,
    /// max-rE weights per ACN channel (all ones when unweighted).
    pub max_re_weights: Vec<f32>,
    /// Retained SVD rank of the design solve (see `DecodeQuality`).
    pub rank: usize,
    /// Condition number of the retained design solve.
    pub condition_number: f64,
    /// Relative reconstruction error of the design solve.
    pub reconstruction_error: f64,
    /// Largest absolute coefficient in the composed matrix.
    pub peak_coefficient: f64,
}

/// Quality of the regularized design solve and composed decoder matrix.
///
/// Mode matching solves the physical speaker geometry; `AllRAD` solves its virtual
/// sphere before projecting to the physical speakers. Rank, singular values and
/// reconstruction error describe that unweighted solve. A full `AllRAD` design
/// rank does not certify physical layout coverage or rotation invariance.
#[derive(Debug, Clone, Copy)]
pub struct DecodeQuality {
    /// Number of singular modes retained above the relative rank threshold.
    pub rank: usize,
    /// Largest singular value of the design's spherical-harmonic matrix.
    pub largest_singular_value: f64,
    /// Smallest retained singular value; discarded modes are excluded.
    pub smallest_retained_singular_value: f64,
    /// Largest/smallest retained singular-value ratio; excludes discarded modes.
    pub condition_number: f64,
    /// Normalized Frobenius residual of the unweighted regularized design solve.
    pub reconstruction_error: f64,
    /// Largest absolute coefficient after weighting and physical composition.
    /// This bounds individual coefficients, not summed output sample peaks.
    pub peak_coefficient: f64,
}

impl DecodeMatrix {
    /// Build a basic decode matrix (no max-rE weighting).
    ///
    /// Uses unweighted mode matching for low-frequency dual-band decoding.
    /// Reproduction of velocity moments depends on the physical layout's rank
    /// and the regularized solve; sparse or degenerate layouts cannot preserve
    /// every three-dimensional component.
    pub fn build_basic(order: usize, speaker_config: &SpeakerConfig) -> Result<Self, String> {
        Self::build(order, speaker_config, false)
    }

    /// Build a max-rE decode matrix.
    ///
    /// Applies max-rE per-degree weights to concentrate energy toward the
    /// intended direction.  Appropriate for high-frequency decoding.
    pub fn build_maxre(order: usize, speaker_config: &SpeakerConfig) -> Result<Self, String> {
        Self::build(order, speaker_config, true)
    }

    /// Build a true `AllRAD` decoder: virtual-sphere mode matching followed by
    /// setup-time VBAP projection to the physical layout.
    pub fn build_allrad(
        order: usize,
        speaker_config: &SpeakerConfig,
        apply_max_re: bool,
    ) -> Result<Self, String> {
        validate_order(order)?;
        let ambi_ch = channel_count(order);
        let physical: Vec<_> = speaker_config
            .speakers
            .iter()
            .filter(|speaker| !speaker.is_lfe)
            .collect();
        if physical.is_empty() {
            return Err("No non-LFE speakers in config".into());
        }

        let virtual_count = ALLRAD_VIRTUAL_SPEAKERS
            .get(order)
            .copied()
            .ok_or_else(|| format!("No AllRAD grid for order {order}"))?;
        let directions = fibonacci_sphere(virtual_count);

        // D_virtual = Y_virtual (Y_virtual^T Y_virtual)^-1.  The regularized
        // SVD implementation is shared with the legacy path and is performed
        // only during construction.
        let mut virtual_y = vec![0.0_f64; virtual_count * ambi_ch];
        let mut sh = vec![0.0_f64; ambi_ch];
        for (index, direction) in directions.iter().enumerate() {
            spherical_harmonics_vector(order, direction.azimuth, direction.elevation, &mut sh);
            virtual_y[index * ambi_ch..(index + 1) * ambi_ch].copy_from_slice(&sh);
        }
        let (virtual_decode, mut quality) =
            mode_matching_decode(&virtual_y, virtual_count, ambi_ch)?;

        let max_re = if apply_max_re {
            compute_max_re_weights(order)
        } else {
            vec![1.0; ambi_ch]
        };
        for row in 0..virtual_count {
            for channel in 0..ambi_ch {
                virtual_y[row * ambi_ch + channel] =
                    virtual_decode[row * ambi_ch + channel] * max_re[channel];
            }
        }

        // P[speaker, virtual] is the setup-time VBAP remapping.  Its columns
        // are unit-energy panning vectors; LFE rows stay zero by construction.
        let mut physical_from_virtual =
            vec![0.0_f64; speaker_config.total_channels * virtual_count];
        let has_height = physical.iter().any(|speaker| speaker.elevation.abs() > 1.0);
        let physical_vectors: Vec<_> = physical
            .iter()
            .map(|speaker| (speaker.channel, speaker.to_cartesian()))
            .collect();
        let hull_3d = has_height.then(|| Vbap3dHull::new(&physical_vectors));
        for (virtual_index, direction) in directions.iter().enumerate() {
            let mut gains = vec![0.0_f64; speaker_config.total_channels];
            if let Some(hull) = &hull_3d {
                hull.pan(direction.vector, &mut gains);
            } else {
                vbap_2d(&physical_vectors, direction.azimuth, &mut gains);
            }
            for (channel, gain) in gains.into_iter().enumerate() {
                physical_from_virtual[channel * virtual_count + virtual_index] = gain;
            }
        }

        // Compose P * D_virtual into the same row-major representation used by
        // the legacy decoder.  The virtual-speaker stage is therefore explicit
        // in construction and inspectable through the metadata below.
        let mut matrix = vec![0.0_f32; speaker_config.total_channels * ambi_ch];
        for channel in 0..speaker_config.total_channels {
            for acn in 0..ambi_ch {
                let mut value = 0.0_f64;
                for virtual_index in 0..virtual_count {
                    value += physical_from_virtual[channel * virtual_count + virtual_index]
                        * virtual_y[virtual_index * ambi_ch + acn];
                }
                matrix[channel * ambi_ch + acn] = value as f32;
            }
        }

        quality.peak_coefficient = matrix
            .iter()
            .map(|value| f64::from(value.abs()))
            .fold(0.0, f64::max);
        if quality.peak_coefficient > 8.0 || !quality.peak_coefficient.is_finite() {
            return Err(format!(
                "AllRAD decode is ill-conditioned: peak coefficient {:.3} exceeds 8.0",
                quality.peak_coefficient
            ));
        }

        Ok(Self {
            ambi_channels: ambi_ch,
            speaker_count: speaker_config.total_channels,
            matrix,
            max_re_weights: max_re.into_iter().map(|weight| weight as f32).collect(),
            algorithm: DecodeAlgorithm::AllRad,
            virtual_speaker_count: virtual_count,
            quality,
        })
    }

    /// Build a decode matrix for the given Ambisonics order and target speaker layout.
    ///
    /// Uses mode-matching (pseudoinverse of Y matrix) with optional max-rE weighting.
    pub fn build(
        order: usize,
        speaker_config: &SpeakerConfig,
        apply_max_re: bool,
    ) -> Result<Self, String> {
        validate_order(order)?;
        let ambi_ch = channel_count(order);
        let speakers: Vec<_> = speaker_config
            .speakers
            .iter()
            .filter(|s| !s.is_lfe)
            .collect();
        let num_speakers = speakers.len();

        if num_speakers == 0 {
            return Err("No non-LFE speakers in config".into());
        }
        // Build the Y matrix [num_speakers × ambi_ch]
        // Y[s][n] = Y_n(azimuth_s, elevation_s)
        let mut y_matrix = vec![0.0_f64; num_speakers * ambi_ch];
        let mut sh_buffer = vec![0.0_f64; ambi_ch];
        for (s, spk) in speakers.iter().enumerate() {
            let az = deg_to_rad(f64::from(spk.azimuth));
            let el = deg_to_rad(f64::from(spk.elevation));
            spherical_harmonics_vector(order, az, el, &mut sh_buffer);
            let sh = &sh_buffer;
            for (n, &val) in sh.iter().enumerate() {
                y_matrix[s * ambi_ch + n] = val;
            }
        }

        // Compute decode matrix via regularized mode-matching: D = Y(YᵀY + εI)⁻¹
        let (decode, mut quality) = mode_matching_decode(&y_matrix, num_speakers, ambi_ch)?;

        // Compute max-rE weights
        let max_re = if apply_max_re {
            compute_max_re_weights(order)
        } else {
            vec![1.0; ambi_ch]
        };

        // Apply max-rE weights and convert to f32
        let mut matrix = vec![0.0_f32; num_speakers * ambi_ch];
        for s in 0..num_speakers {
            for n in 0..ambi_ch {
                matrix[s * ambi_ch + n] = (decode[s * ambi_ch + n] * max_re[n] as f64) as f32;
            }
        }
        quality.peak_coefficient = matrix
            .iter()
            .map(|value| f64::from(value.abs()))
            .fold(0.0, f64::max);
        if quality.peak_coefficient > 8.0 {
            return Err(format!(
                "Ambisonics decode is ill-conditioned: peak coefficient {:.3} exceeds 8.0 (rank {}/{})",
                quality.peak_coefficient, quality.rank, ambi_ch
            ));
        }

        // Map decode matrix rows to actual output channel indices
        // (accounting for LFE channels that are skipped)
        let total_channels = speaker_config.total_channels;
        let mut full_matrix = vec![0.0_f32; total_channels * ambi_ch];
        for (s, spk) in speakers.iter().enumerate() {
            for n in 0..ambi_ch {
                full_matrix[spk.channel * ambi_ch + n] = matrix[s * ambi_ch + n];
            }
        }

        Ok(Self {
            ambi_channels: ambi_ch,
            speaker_count: total_channels,
            matrix: full_matrix,
            max_re_weights: max_re.into_iter().map(|w| w as f32).collect(),
            algorithm: DecodeAlgorithm::ModeMatching,
            virtual_speaker_count: 0,
            quality,
        })
    }

    /// Build a mode-matching decode matrix for user-defined geometry.
    ///
    /// Same regularized pseudoinverse, max-rE weights, LFE silence and
    /// peak-gain bound as [`DecodeMatrix::build`]; only the speaker source
    /// differs. Channel index is the position inside the custom layout.
    ///
    /// # Errors
    ///
    /// Returns a message when the layout or order is invalid (order 0 is
    /// rejected; only 1 through `MAX_ORDER` are accepted), no non-LFE
    /// speaker exists, or the composed peak coefficient exceeds 8.0.
    pub fn build_for_custom(
        order: usize,
        layout: &CustomLayout,
        apply_max_re: bool,
    ) -> Result<Self, String> {
        layout.validate()?;
        validate_custom_order(order)?;
        let ambi_ch = channel_count(order);
        let speakers: Vec<(usize, &crate::custom_layout::CustomSpeaker)> = layout
            .speakers
            .iter()
            .enumerate()
            .filter(|(_, speaker)| !speaker.is_lfe)
            .collect();
        let num_speakers = speakers.len();

        if num_speakers == 0 {
            return Err("No non-LFE speakers in config".into());
        }
        let mut y_matrix = vec![0.0_f64; num_speakers * ambi_ch];
        let mut sh_buffer = vec![0.0_f64; ambi_ch];
        for (s, (_, speaker)) in speakers.iter().enumerate() {
            let az = deg_to_rad(f64::from(speaker.azimuth_deg));
            let el = deg_to_rad(f64::from(speaker.elevation_deg));
            spherical_harmonics_vector(order, az, el, &mut sh_buffer);
            let sh = &sh_buffer;
            for (n, &val) in sh.iter().enumerate() {
                y_matrix[s * ambi_ch + n] = val;
            }
        }

        let (decode, mut quality) = mode_matching_decode(&y_matrix, num_speakers, ambi_ch)?;

        let max_re = if apply_max_re {
            compute_max_re_weights(order)
        } else {
            vec![1.0; ambi_ch]
        };

        let mut matrix = vec![0.0_f32; num_speakers * ambi_ch];
        for s in 0..num_speakers {
            for n in 0..ambi_ch {
                matrix[s * ambi_ch + n] = (decode[s * ambi_ch + n] * max_re[n] as f64) as f32;
            }
        }
        quality.peak_coefficient = matrix
            .iter()
            .map(|value| f64::from(value.abs()))
            .fold(0.0, f64::max);
        if quality.peak_coefficient > 8.0 {
            return Err(format!(
                "Ambisonics decode is ill-conditioned: peak coefficient {:.3} exceeds 8.0 (rank {}/{})",
                quality.peak_coefficient, quality.rank, ambi_ch
            ));
        }

        let total_channels = layout.total_channels();
        let mut full_matrix = vec![0.0_f32; total_channels * ambi_ch];
        for (s, &(channel, _)) in speakers.iter().enumerate() {
            for n in 0..ambi_ch {
                full_matrix[channel * ambi_ch + n] = matrix[s * ambi_ch + n];
            }
        }

        Ok(Self {
            ambi_channels: ambi_ch,
            speaker_count: total_channels,
            matrix: full_matrix,
            max_re_weights: max_re.into_iter().map(|w| w as f32).collect(),
            algorithm: DecodeAlgorithm::ModeMatching,
            virtual_speaker_count: 0,
            quality,
        })
    }

    /// Build an `AllRAD` decoder for user-defined geometry.
    ///
    /// Same virtual-sphere decode plus setup-time VBAP remap as
    /// [`DecodeMatrix::build_allrad`]; only the physical speaker source
    /// differs. Virtual directions outside the physical VBAP hull fall back to
    /// the same bounded nearest-speaker projection.
    ///
    /// # Errors
    ///
    /// Returns a message when the layout or order is invalid (order 0 is
    /// rejected; only 1 through `MAX_ORDER` are accepted), no non-LFE
    /// speaker exists, or the composed peak coefficient exceeds 8.0.
    pub fn build_allrad_for_custom(
        order: usize,
        layout: &CustomLayout,
        apply_max_re: bool,
    ) -> Result<Self, String> {
        layout.validate()?;
        validate_custom_order(order)?;
        let ambi_ch = channel_count(order);
        let physical: Vec<(usize, &crate::custom_layout::CustomSpeaker)> = layout
            .speakers
            .iter()
            .enumerate()
            .filter(|(_, speaker)| !speaker.is_lfe)
            .collect();
        if physical.is_empty() {
            return Err("No non-LFE speakers in config".into());
        }

        let virtual_count = ALLRAD_VIRTUAL_SPEAKERS
            .get(order)
            .copied()
            .ok_or_else(|| format!("No AllRAD grid for order {order}"))?;
        let directions = fibonacci_sphere(virtual_count);

        let mut virtual_y = vec![0.0_f64; virtual_count * ambi_ch];
        let mut sh = vec![0.0_f64; ambi_ch];
        for (index, direction) in directions.iter().enumerate() {
            spherical_harmonics_vector(order, direction.azimuth, direction.elevation, &mut sh);
            virtual_y[index * ambi_ch..(index + 1) * ambi_ch].copy_from_slice(&sh);
        }
        let (virtual_decode, mut quality) =
            mode_matching_decode(&virtual_y, virtual_count, ambi_ch)?;

        let max_re = if apply_max_re {
            compute_max_re_weights(order)
        } else {
            vec![1.0; ambi_ch]
        };
        for row in 0..virtual_count {
            for channel in 0..ambi_ch {
                virtual_y[row * ambi_ch + channel] =
                    virtual_decode[row * ambi_ch + channel] * max_re[channel];
            }
        }

        let total_channels = layout.total_channels();
        let mut physical_from_virtual = vec![0.0_f64; total_channels * virtual_count];
        let has_height = physical
            .iter()
            .any(|(_, speaker)| speaker.elevation_deg.abs() > 1.0);
        let physical_vectors: Vec<(usize, [f32; 3])> = physical
            .iter()
            .map(|(channel, speaker)| (*channel, speaker.to_cartesian()))
            .collect();
        let hull_3d = has_height.then(|| Vbap3dHull::new(&physical_vectors));
        for (virtual_index, direction) in directions.iter().enumerate() {
            let mut gains = vec![0.0_f64; total_channels];
            if let Some(hull) = &hull_3d {
                hull.pan(direction.vector, &mut gains);
            } else {
                vbap_2d(&physical_vectors, direction.azimuth, &mut gains);
            }
            for (channel, gain) in gains.into_iter().enumerate() {
                physical_from_virtual[channel * virtual_count + virtual_index] = gain;
            }
        }

        let mut matrix = vec![0.0_f32; total_channels * ambi_ch];
        for channel in 0..total_channels {
            for acn in 0..ambi_ch {
                let mut value = 0.0_f64;
                for virtual_index in 0..virtual_count {
                    value += physical_from_virtual[channel * virtual_count + virtual_index]
                        * virtual_y[virtual_index * ambi_ch + acn];
                }
                matrix[channel * ambi_ch + acn] = value as f32;
            }
        }

        quality.peak_coefficient = matrix
            .iter()
            .map(|value| f64::from(value.abs()))
            .fold(0.0, f64::max);
        if quality.peak_coefficient > 8.0 || !quality.peak_coefficient.is_finite() {
            return Err(format!(
                "AllRAD decode is ill-conditioned: peak coefficient {:.3} exceeds 8.0",
                quality.peak_coefficient
            ));
        }

        Ok(Self {
            ambi_channels: ambi_ch,
            speaker_count: total_channels,
            matrix,
            max_re_weights: max_re.into_iter().map(|weight| weight as f32).collect(),
            algorithm: DecodeAlgorithm::AllRad,
            virtual_speaker_count: virtual_count,
            quality,
        })
    }

    /// Snapshots this decoder for export, archival or test comparison.
    ///
    /// The returned [`DecoderExport`] is archival/comparison-only (see its
    /// docs); it cannot be imported back into a live decoder.
    #[must_use]
    pub fn export(&self) -> DecoderExport {
        let quality = self.quality();
        DecoderExport {
            algorithm: match self.algorithm {
                DecodeAlgorithm::ModeMatching => "mode_matching".to_owned(),
                DecodeAlgorithm::AllRad => "allrad".to_owned(),
            },
            ambi_channels: self.ambi_channels,
            speaker_count: self.speaker_count,
            virtual_speaker_count: self.virtual_speaker_count,
            matrix: self.matrix.clone(),
            max_re_weights: self.max_re_weights.clone(),
            rank: quality.rank,
            condition_number: quality.condition_number,
            reconstruction_error: quality.reconstruction_error,
            peak_coefficient: quality.peak_coefficient,
        }
    }

    /// Apply the decode matrix to a frame of Ambisonics input.
    /// `input`: interleaved Ambisonics samples for one frame (length = `ambi_channels`)
    /// `output`: speaker feeds for one frame (length = `speaker_count`)
    #[inline]
    pub fn decode_frame(&self, input: &[f32], output: &mut [f32]) {
        debug_assert!(input.len() >= self.ambi_channels);
        debug_assert!(output.len() >= self.speaker_count);

        let input = &input[..self.ambi_channels];
        for (s, out_sample) in output.iter_mut().enumerate().take(self.speaker_count) {
            let row_offset = s * self.ambi_channels;
            let mut sum = 0.0_f32;
            let row = &self.matrix[row_offset..row_offset + self.ambi_channels];

            for (coef, &in_sample) in row.iter().zip(input.iter()) {
                sum = coef.mul_add(in_sample, sum);
            }
            *out_sample = sum;
        }
    }

    #[must_use]
    pub fn quality(&self) -> DecodeQuality {
        self.quality
    }
}

fn validate_order(order: usize) -> Result<(), String> {
    if order > crate::spherical_harmonics::MAX_ORDER {
        return Err(format!(
            "Ambisonics order must be at most {}, got {order}",
            crate::spherical_harmonics::MAX_ORDER
        ));
    }
    Ok(())
}

/// Order guard for the custom builders: 1 through `MAX_ORDER`.
///
/// The shared [`validate_order`] only caps the top end (its direct-call
/// order-0 behavior is frozen legacy for the named builders, whose plugin
/// constructors reject 0 separately). Custom builders are new API and take
/// the full guard so `build_for_custom(0)` and
/// `build_allrad_for_custom(0)` fail instead of entering a degenerate solve.
fn validate_custom_order(order: usize) -> Result<(), String> {
    if !(1..=crate::spherical_harmonics::MAX_ORDER).contains(&order) {
        return Err(format!(
            "Ambisonics order must be between 1 and {}, got {order}",
            crate::spherical_harmonics::MAX_ORDER
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Direction {
    vector: [f64; 3],
    azimuth: f64,
    elevation: f64,
}

fn fibonacci_sphere(count: usize) -> Vec<Direction> {
    let golden_angle = std::f64::consts::PI * (3.0 - 5.0_f64.sqrt());
    (0..count)
        .map(|index| {
            let y = 1.0 - 2.0 * (index as f64 + 0.5) / count as f64;
            let radius = (1.0 - y * y).max(0.0).sqrt();
            let azimuth = (index as f64 * golden_angle).rem_euclid(2.0 * std::f64::consts::PI);
            let vector = [radius * azimuth.sin(), radius * azimuth.cos(), y];
            Direction {
                vector,
                azimuth: vector[0].atan2(vector[1]),
                elevation: vector[2].asin(),
            }
        })
        .collect()
}

fn vbap_2d(physical: &[(usize, [f32; 3])], source_azimuth: f64, gains: &mut [f64]) {
    if physical.is_empty() {
        return;
    }
    if physical.len() == 1 {
        gains[physical[0].0] = 1.0;
        return;
    }
    let mut entries: Vec<_> = physical
        .iter()
        .map(|&(channel, vector)| (channel, f64::from(vector[0]).atan2(f64::from(vector[1]))))
        .collect();
    entries.sort_by(|a, b| a.1.total_cmp(&b.1));

    let mut best: Option<([usize; 2], [f64; 2], f64)> = None;
    for index in 0..entries.len() {
        let next = (index + 1) % entries.len();
        let first_azimuth = entries[index].1;
        let second_azimuth = entries[next].1;
        let span = (second_azimuth - first_azimuth).rem_euclid(2.0 * std::f64::consts::PI);
        if span <= 1e-8 || span > std::f64::consts::PI + 1e-8 {
            continue;
        }
        let offset = (source_azimuth - first_azimuth).rem_euclid(2.0 * std::f64::consts::PI);
        if offset > span + 1e-8 {
            continue;
        }
        let v1 = [first_azimuth.sin(), first_azimuth.cos()];
        let v2 = [second_azimuth.sin(), second_azimuth.cos()];
        let source = [source_azimuth.sin(), source_azimuth.cos()];
        let determinant = v1[0] * v2[1] - v2[0] * v1[1];
        if determinant.abs() < 1e-10 {
            continue;
        }
        let raw = [
            (source[0] * v2[1] - v2[0] * source[1]) / determinant,
            (v1[0] * source[1] - source[0] * v1[1]) / determinant,
        ];
        if raw[0] < -1e-7 || raw[1] < -1e-7 {
            continue;
        }
        let norm = (raw[0] * raw[0] + raw[1] * raw[1]).sqrt().max(1e-12);
        let candidate = [raw[0] / norm, raw[1] / norm];
        if best.is_none() || candidate[0].min(candidate[1]) > best.unwrap().2 {
            best = Some((
                [entries[index].0, entries[next].0],
                candidate,
                candidate[0].min(candidate[1]),
            ));
        }
    }

    if let Some((channels, candidate, _)) = best {
        gains[channels[0]] = candidate[0];
        gains[channels[1]] = candidate[1];
    } else {
        let nearest = physical
            .iter()
            .min_by(|(_, a), (_, b)| {
                let da =
                    1.0 - (f64::from(a[0]) * source_azimuth.sin() + f64::from(a[1]) * source_azimuth.cos());
                let db =
                    1.0 - (f64::from(b[0]) * source_azimuth.sin() + f64::from(b[1]) * source_azimuth.cos());
                da.total_cmp(&db)
            })
            .expect("physical is non-empty");
        gains[nearest.0] = 1.0;
    }
}

/// Precomputed 3D spherical convex-hull (Delaunay) triangulation for `AllRAD` VBAP.
///
/// Follows Zotter & Frank (2012): adds imaginary nadir/zenith vertices when the
/// physical speaker layout leaves a polar cap open so the convex hull covers the
/// entire unit sphere symmetrically without snapping lower-hemisphere directions
/// to nearest ear-level speakers or breaking L/R symmetry on coplanar height quads.
type VbapTriangle = ([Option<usize>; 3], [[f64; 3]; 3]);

struct Vbap3dHull {
    physical: Vec<(usize, [f32; 3])>,
    triangles: Vec<VbapTriangle>,
}

impl Vbap3dHull {
    fn new(physical: &[(usize, [f32; 3])]) -> Self {
        let mut vertices: Vec<(Option<usize>, [f64; 3])> = physical
            .iter()
            .map(|&(ch, v)| {
                let v64 = [f64::from(v[0]), f64::from(v[1]), f64::from(v[2])];
                let norm = (v64[0] * v64[0] + v64[1] * v64[1] + v64[2] * v64[2]).sqrt();
                let unit = if norm > 1e-12 {
                    [v64[0] / norm, v64[1] / norm, v64[2] / norm]
                } else {
                    v64
                };
                (Some(ch), unit)
            })
            .collect();

        // Add imaginary nadir/zenith speakers when no physical speaker covers the poles.
        if !vertices.iter().any(|(_, v)| v[2] < -0.1) {
            vertices.push((None, [0.0, 0.0, -1.0]));
        }
        if !vertices.iter().any(|(_, v)| v[2] > 0.85) {
            vertices.push((None, [0.0, 0.0, 1.0]));
        }

        let n_verts = vertices.len();
        let mut triangles = Vec::new();
        for i in 0..n_verts {
            let vi = vertices[i].1;
            for j in (i + 1)..n_verts {
                let vj = vertices[j].1;
                let e1 = [vj[0] - vi[0], vj[1] - vi[1], vj[2] - vi[2]];
                for k in (j + 1)..n_verts {
                    let vk = vertices[k].1;
                    let e2 = [vk[0] - vi[0], vk[1] - vi[1], vk[2] - vi[2]];
                    let mut normal = [
                        e1[1] * e2[2] - e1[2] * e2[1],
                        e1[2] * e2[0] - e1[0] * e2[2],
                        e1[0] * e2[1] - e1[1] * e2[0],
                    ];
                    let n_len =
                        (normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2])
                            .sqrt();
                    if n_len < 1e-10 {
                        continue;
                    }
                    normal[0] /= n_len;
                    normal[1] /= n_len;
                    normal[2] /= n_len;
                    let mut d = normal[0] * vi[0] + normal[1] * vi[1] + normal[2] * vi[2];
                    if d < 0.0 {
                        normal[0] = -normal[0];
                        normal[1] = -normal[1];
                        normal[2] = -normal[2];
                        d = -d;
                    }
                    // Empty-circumcap test: all other vertices must lie on or behind this face.
                    let mut is_hull_face = true;
                    for (m, (_, vm)) in vertices.iter().enumerate() {
                        if m == i || m == j || m == k {
                            continue;
                        }
                        let proj = normal[0] * vm[0] + normal[1] * vm[1] + normal[2] * vm[2];
                        if proj > d + 1e-7 {
                            is_hull_face = false;
                            break;
                        }
                    }
                    if !is_hull_face {
                        continue;
                    }
                    let matrix = [
                        [vi[0], vj[0], vk[0]],
                        [vi[1], vj[1], vk[1]],
                        [vi[2], vj[2], vk[2]],
                    ];
                    triangles.push(([vertices[i].0, vertices[j].0, vertices[k].0], matrix));
                }
            }
        }

        Self {
            physical: physical.to_vec(),
            triangles,
        }
    }

    fn pan(&self, source: [f64; 3], gains: &mut [f64]) {
        if self.physical.len() < 3 || self.triangles.is_empty() {
            vbap_2d(&self.physical, source[0].atan2(source[1]), gains);
            return;
        }
        // Average over all containing convex-hull triangles (unique almost everywhere,
        // and guarantees exact L/R symmetry on shared edges or coplanar quads).
        let mut hit_count = 0usize;
        for &(channels, matrix) in &self.triangles {
            let Some(raw) = solve_3x3(matrix, source) else {
                continue;
            };
            if raw.iter().any(|g| *g < -1e-7) {
                continue;
            }
            let clamped = [raw[0].max(0.0), raw[1].max(0.0), raw[2].max(0.0)];
            let norm = (clamped[0] * clamped[0] + clamped[1] * clamped[1] + clamped[2] * clamped[2])
                .sqrt()
                .max(1e-12);
            for idx in 0..3 {
                if let Some(ch) = channels[idx] {
                    gains[ch] += clamped[idx] / norm;
                }
            }
            hit_count += 1;
        }
        if hit_count > 0 {
            if hit_count > 1 {
                let inv = 1.0 / hit_count as f64;
                for g in gains.iter_mut() {
                    *g *= inv;
                }
            }
            return;
        }
        let nearest = self
            .physical
            .iter()
            .max_by(|(_, a), (_, b)| {
                let da =
                    f64::from(a[0]) * source[0] + f64::from(a[1]) * source[1] + f64::from(a[2]) * source[2];
                let db =
                    f64::from(b[0]) * source[0] + f64::from(b[1]) * source[1] + f64::from(b[2]) * source[2];
                da.total_cmp(&db)
            })
            .expect("physical is non-empty");
        gains[nearest.0] = 1.0;
    }
}

#[cfg(test)]
fn vbap_3d(physical: &[(usize, [f32; 3])], source: [f64; 3], gains: &mut [f64]) {
    Vbap3dHull::new(physical).pan(source, gains);
}

fn solve_3x3(matrix: [[f64; 3]; 3], rhs: [f64; 3]) -> Option<[f64; 3]> {
    let determinant = matrix[0][0] * (matrix[1][1] * matrix[2][2] - matrix[1][2] * matrix[2][1])
        - matrix[0][1] * (matrix[1][0] * matrix[2][2] - matrix[1][2] * matrix[2][0])
        + matrix[0][2] * (matrix[1][0] * matrix[2][1] - matrix[1][1] * matrix[2][0]);
    if determinant.abs() < 1e-10 {
        return None;
    }
    let mut result = [0.0; 3];
    for column in 0..3 {
        let mut replaced = matrix;
        for row in 0..3 {
            replaced[row][column] = rhs[row];
        }
        let det = replaced[0][0]
            * (replaced[1][1] * replaced[2][2] - replaced[1][2] * replaced[2][1])
            - replaced[0][1] * (replaced[1][0] * replaced[2][2] - replaced[1][2] * replaced[2][0])
            + replaced[0][2] * (replaced[1][0] * replaced[2][1] - replaced[1][1] * replaced[2][0]);
        result[column] = det / determinant;
    }
    Some(result)
}

/// Compute max-rE weights for a given Ambisonics order.
///
/// max-rE weighting maximises the energy concentration vector magnitude,
/// improving spatial resolution at the cost of some diffuseness.
///
/// For decoder order `N`, the exact degree weight is `P_l(r_E)`, where `r_E`
/// is the largest root of `P_(N+1)` and `P_l` is a Legendre polynomial.
fn compute_max_re_weights(order: usize) -> Vec<f64> {
    let degree_weights: &[f64] = match order {
        0 => &[1.0],
        1 => &[1.0, 0.577_350_269_189_625_8],
        2 => &[1.0, 0.774_596_669_241_483_4, 0.4],
        3 => &[
            1.0,
            0.861_136_311_594_052_6,
            0.612_333_620_718_713_8,
            0.304_746_984_955_207_9,
        ],
        4 => &[
            1.0,
            0.906_179_845_938_664,
            0.731_742_869_778_131_2,
            0.501_031_171_044_662,
            0.245_735_459_094_911_9,
        ],
        5 => &[
            1.0,
            0.932_469_514_203_152,
            0.804_249_092_377_393_5,
            0.628_249_924_643_688_8,
            0.422_005_009_270_622_8,
            0.205_712_311_059_622_7,
        ],
        6 => &[
            1.0,
            0.949_107_912_342_758_4,
            0.851_208_743_907_443_7,
            0.713_742_981_601_320_3,
            0.547_076_886_699_035_9,
            0.363_628_618_005_559_6,
            0.176_827_725_006_924_9,
        ],
        7 => &[
            1.0,
            0.960_289_856_497_536_3,
            0.883_234_912_738_088_3,
            0.773_409_308_346_430_4,
            0.637_293_764_466_675_6,
            0.482_848_681_050_517_1,
            0.318_992_129_110_484_2,
            0.155_018_812_890_350_5,
        ],
        _ => unreachable!("order must be validated against MAX_ORDER"),
    };
    let ambi_ch = channel_count(order);
    let mut weights = Vec::with_capacity(ambi_ch);
    for acn in 0..ambi_ch {
        let (l, _m) = spherical_harmonics::acn_to_degree_index(acn);
        weights.push(degree_weights[l as usize]);
    }
    weights
}

/// Compute the mode-matching decode matrix D [speakers × `ambi_ch`].
///
/// D = Y × (`YᵀY` + εI)⁻¹ where Y[s][n] = `SH_n(speaker_s_position)`.
///
/// Tikhonov regularization (εI) handles rank-deficient layouts, e.g. 5.1 where
/// all speakers sit at elevation 0° making the Z-harmonic column zero.
fn mode_matching_decode(
    y: &[f64],
    rows: usize,
    cols: usize,
) -> Result<(Vec<f64>, DecodeQuality), String> {
    let y_matrix = DMatrix::from_row_slice(rows, cols, y);
    let svd = y_matrix.svd(true, true);
    let u = svd.u.ok_or("SVD did not produce U")?;
    let v_t = svd.v_t.ok_or("SVD did not produce V^T")?;
    let sigma_max = svd.singular_values.iter().copied().fold(0.0, f64::max);
    if !sigma_max.is_finite() || sigma_max <= f64::EPSILON {
        return Err("Speaker geometry has no usable spherical-harmonic rank".into());
    }
    let rank_threshold = sigma_max * 1e-7;
    let lambda = sigma_max * 1e-6;
    let rank = svd
        .singular_values
        .iter()
        .filter(|&&sigma| sigma > rank_threshold)
        .count();
    let sigma_min = svd
        .singular_values
        .iter()
        .copied()
        .filter(|&sigma| sigma > rank_threshold)
        .fold(f64::INFINITY, f64::min);

    // D = U diag(sigma/(sigma^2+lambda^2)) V^T.  This is a
    // rank-revealing, scale-relative Tikhonov pseudoinverse transpose and does
    // not square the geometry condition number through normal equations.
    let mut decode = vec![0.0; rows * cols];
    for s in 0..rows {
        for n in 0..cols {
            let mut sum = 0.0;
            for k in 0..svd.singular_values.len() {
                let sigma = svd.singular_values[k];
                if sigma > rank_threshold {
                    let inverse = sigma / (sigma * sigma + lambda * lambda);
                    sum += u[(s, k)] * inverse * v_t[(k, n)];
                }
            }
            decode[s * cols + n] = sum;
        }
    }

    let mut reconstruction_error = 0.0;
    for i in 0..cols {
        for j in 0..cols {
            let reconstructed = (0..rows)
                .map(|s| y[s * cols + i] * decode[s * cols + j])
                .sum::<f64>();
            let expected = if i == j { 1.0 } else { 0.0 };
            reconstruction_error += (reconstructed - expected).powi(2);
        }
    }
    reconstruction_error = (reconstruction_error / cols as f64).sqrt();

    Ok((
        decode,
        DecodeQuality {
            rank,
            largest_singular_value: sigma_max,
            smallest_retained_singular_value: sigma_min,
            condition_number: sigma_max / sigma_min,
            reconstruction_error,
            peak_coefficient: 0.0,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sotf_host::speaker_config::get_speaker_config;

    #[test]
    fn test_build_foa_5_1() {
        let config = get_speaker_config("5.1").expect("5.1 config should exist");
        let dm = DecodeMatrix::build(1, config, false).expect("Should build FOA 5.1 matrix");
        assert_eq!(dm.ambi_channels, 4);
        assert_eq!(dm.speaker_count, config.total_channels);
    }

    #[test]
    fn test_build_foa_7_1_4() {
        let config = get_speaker_config("7.1.4").expect("7.1.4 config should exist");
        let dm = DecodeMatrix::build(1, config, true).expect("Should build FOA 7.1.4 matrix");
        assert_eq!(dm.ambi_channels, 4);
        assert_eq!(dm.speaker_count, config.total_channels);
    }

    #[test]
    fn test_build_soa_7_1_4() {
        let config = get_speaker_config("7.1.4").expect("7.1.4 config should exist");
        let dm = DecodeMatrix::build(2, config, true).expect("Should build SOA 7.1.4 matrix");
        assert_eq!(dm.ambi_channels, 9);
        assert_eq!(dm.speaker_count, config.total_channels);
    }

    #[test]
    fn test_underdetermined_layout_reports_rank_loss() {
        let config = get_speaker_config("2.0").expect("2.0 config should exist");
        let matrix = DecodeMatrix::build(2, config, false).unwrap();
        assert!(matrix.quality().rank <= 2);
        assert!(matrix.matrix.iter().all(|value| value.is_finite()));
    }

    #[test]
    fn test_energy_preservation_foa() {
        let config = get_speaker_config("5.1").expect("5.1 config should exist");
        let dm = DecodeMatrix::build(1, config, false).expect("build");

        // Encode a signal from front (az=0, el=0) into FOA
        let foa_input = [1.0_f32, 0.0, 0.0, 1.0]; // W=1, Y=0, Z=0, X=1 (front source)
        let mut output = vec![0.0_f32; config.total_channels];
        dm.decode_frame(&foa_input, &mut output);

        // Check that total energy is non-zero and reasonable
        let energy: f32 = output.iter().map(|s| s * s).sum();
        assert!(energy > 0.1, "Energy should be significant, got {energy}");
        assert!(energy < 10.0, "Energy should not explode, got {energy}");
    }

    #[test]
    fn test_omnidirectional_signal() {
        let config = get_speaker_config("5.1").expect("5.1 config should exist");
        let dm = DecodeMatrix::build(1, config, false).expect("build");

        // Pure W signal (omnidirectional) should produce roughly equal levels at all non-LFE speakers
        let foa_input = [1.0_f32, 0.0, 0.0, 0.0];
        let mut output = vec![0.0_f32; config.total_channels];
        dm.decode_frame(&foa_input, &mut output);

        // Gather non-LFE speaker levels
        let non_lfe: Vec<f32> = config
            .speakers
            .iter()
            .filter(|s| !s.is_lfe)
            .map(|s| output[s.channel])
            .collect();

        // All non-LFE speakers should have non-zero, positive levels for an omni signal.
        // Mode-matching with regularization on asymmetric layouts (e.g. 5.1 with rear speakers
        // further apart than front) produces non-uniform but reasonable output.
        for (i, &level) in non_lfe.iter().enumerate() {
            assert!(
                level > 0.01,
                "Speaker {i} should have positive output for omni signal, got {level}"
            );
        }
    }

    #[test]
    fn test_max_re_weights() {
        let expected_by_order: &[&[f64]] = &[
            &[1.0, 1.0 / 3.0_f64.sqrt()],
            &[1.0, (3.0_f64 / 5.0).sqrt(), 0.4],
            &[
                1.0,
                0.861_136_311_594_052_6,
                0.612_333_620_718_713_8,
                0.304_746_984_955_207_9,
            ],
        ];

        for (order_index, expected_degrees) in expected_by_order.iter().enumerate() {
            let order = order_index + 1;
            let weights = compute_max_re_weights(order);
            assert_eq!(weights.len(), channel_count(order));
            for (acn, &weight) in weights.iter().enumerate() {
                let (degree, _) = spherical_harmonics::acn_to_degree_index(acn);
                assert!(
                    (weight - expected_degrees[degree as usize]).abs() < 1e-12,
                    "order={order}, acn={acn}, degree={degree}: {weight}"
                );
            }
        }
    }

    #[test]
    fn shipped_layouts_report_bounded_rank_revealing_quality() {
        // `TARGET_LAYOUTS` also carries the user-geometry key, which has no
        // static config; custom quality is covered by the custom builders'
        // own bounded-or-reject tests. Pin the skip so it cannot go stale.
        assert!(crate::params::TARGET_LAYOUTS.contains(&crate::custom_layout::CUSTOM_LAYOUT_KEY));
        for layout in crate::params::TARGET_LAYOUTS
            .iter()
            .filter(|layout| **layout != crate::custom_layout::CUSTOM_LAYOUT_KEY)
        {
            let config = get_speaker_config(layout).unwrap();
            for order in 1..=crate::spherical_harmonics::MAX_ORDER {
                let dm = DecodeMatrix::build(order, config, true).unwrap();
                let quality = dm.quality();
                assert!(quality.rank > 0 && quality.rank <= dm.ambi_channels);
                assert!(quality.largest_singular_value.is_finite());
                assert!(quality.peak_coefficient.is_finite());
                assert!(
                    quality.peak_coefficient <= 8.0,
                    "{layout} order {order}: {quality:?}"
                );
                assert!(quality.reconstruction_error.is_finite());
            }
        }
    }

    #[test]
    fn underdetermined_toa_layout_uses_bounded_pseudoinverse() {
        let config = get_speaker_config("7.1.4").unwrap();
        let dm = DecodeMatrix::build(3, config, true).unwrap();
        assert_eq!(dm.ambi_channels, 16);
        assert!(dm.quality().rank < dm.ambi_channels);
        assert!(dm.matrix.iter().all(|value| value.is_finite()));
    }

    #[test]
    fn public_matrix_builder_rejects_unsupported_order_without_panicking() {
        let config = get_speaker_config("9.1.6").unwrap();
        assert!(
            DecodeMatrix::build(crate::spherical_harmonics::MAX_ORDER + 1, config, true).is_err()
        );
    }

    #[test]
    fn custom_builders_reject_order_zero_and_above_max() {
        use crate::custom_layout::{CustomLayout, CustomSpeaker};
        let layout = CustomLayout {
            name: "stereo".to_owned(),
            speakers: vec![
                CustomSpeaker {
                    label: "FL".to_owned(),
                    azimuth_deg: 30.0,
                    elevation_deg: 0.0,
                    is_lfe: false,
                },
                CustomSpeaker {
                    label: "FR".to_owned(),
                    azimuth_deg: -30.0,
                    elevation_deg: 0.0,
                    is_lfe: false,
                },
            ],
        };
        for order in [0, crate::spherical_harmonics::MAX_ORDER + 1] {
            let mode_matching = DecodeMatrix::build_for_custom(order, &layout, false).unwrap_err();
            assert!(mode_matching.contains("between 1 and"), "{mode_matching}");
            let allrad = DecodeMatrix::build_allrad_for_custom(order, &layout, false).unwrap_err();
            assert!(allrad.contains("between 1 and"), "{allrad}");
        }
    }

    #[test]
    fn dense_directional_response_remains_finite_and_bounded() {
        let config = get_speaker_config("9.1.6").unwrap();
        let dm = DecodeMatrix::build(3, config, true).unwrap();
        let mut encoded = vec![0.0_f64; dm.ambi_channels];
        let mut output = vec![0.0_f32; dm.speaker_count];
        for az_deg in (-180..180).step_by(15) {
            for el_deg in (-75..=75).step_by(15) {
                spherical_harmonics_vector(
                    3,
                    deg_to_rad(f64::from(az_deg)),
                    deg_to_rad(f64::from(el_deg)),
                    &mut encoded,
                );
                let input: Vec<f32> = encoded.iter().map(|value| *value as f32).collect();
                dm.decode_frame(&input, &mut output);
                let energy: f32 = output.iter().map(|value| value * value).sum();
                assert!(energy.is_finite() && energy < 100.0);
            }
        }
    }

    #[test]
    fn allrad_contains_virtual_speaker_and_vbap_stages() {
        let config = get_speaker_config("7.1.4").unwrap();
        let matrix = DecodeMatrix::build_allrad(2, config, false).unwrap();
        assert_eq!(matrix.algorithm, DecodeAlgorithm::AllRad);
        assert_eq!(matrix.virtual_speaker_count, ALLRAD_VIRTUAL_SPEAKERS[2]);
        assert!(matrix.matrix.iter().all(|value| value.is_finite()));
        assert!(matrix.quality().peak_coefficient > 0.0);
    }

    #[test]
    fn allrad_omnidirectional_signal_reaches_every_non_lfe_speaker() {
        let config = get_speaker_config("7.1.4").unwrap();
        let matrix = DecodeMatrix::build_allrad(1, config, false).unwrap();
        let mut output = vec![0.0_f32; config.total_channels];
        matrix.decode_frame(&[1.0, 0.0, 0.0, 0.0], &mut output);
        for speaker in config.speakers.iter().filter(|speaker| !speaker.is_lfe) {
            assert!(
                output[speaker.channel] > 0.01,
                "omni output at {} was {}",
                speaker.label,
                output[speaker.channel]
            );
        }
        assert_eq!(output[3], 0.0); // LFE is never part of AllRAD.
    }

    #[test]
    fn allrad_front_direction_prefers_front_over_rear() {
        let config = get_speaker_config("5.1").unwrap();
        let matrix = DecodeMatrix::build_allrad(1, config, false).unwrap();
        let mut output = vec![0.0_f32; config.total_channels];
        let input = [1.0_f32, 0.0, 0.0, 1.0];
        matrix.decode_frame(&input, &mut output);
        let front_energy = output[0] * output[0] + output[1] * output[1] + output[2] * output[2];
        let rear_energy = output[4] * output[4] + output[5] * output[5];
        assert!(
            front_energy > rear_energy,
            "front={front_energy}, rear={rear_energy}"
        );
    }

    #[test]
    fn allrad_handles_irregular_and_underdetermined_layouts() {
        let config = get_speaker_config("2.0").unwrap();
        let matrix = DecodeMatrix::build_allrad(3, config, true).unwrap();
        assert_eq!(matrix.speaker_count, 2);
        assert!(matrix.matrix.iter().all(|value| value.is_finite()));
        assert!(matrix.quality().rank > 0);
    }

    #[test]
    fn allrad_dense_directional_sweep_is_finite_and_energy_bounded() {
        let config = get_speaker_config("9.1.6").unwrap();
        let matrix = DecodeMatrix::build_allrad(3, config, true).unwrap();
        let mut encoded = vec![0.0_f64; matrix.ambi_channels];
        let mut output = vec![0.0_f32; matrix.speaker_count];
        for azimuth in (-180..180).step_by(20) {
            for elevation in (-80..=80).step_by(20) {
                spherical_harmonics_vector(
                    3,
                    deg_to_rad(f64::from(azimuth)),
                    deg_to_rad(f64::from(elevation)),
                    &mut encoded,
                );
                let input: Vec<f32> = encoded.iter().map(|value| *value as f32).collect();
                matrix.decode_frame(&input, &mut output);
                let energy: f32 = output.iter().map(|value| value * value).sum();
                assert!(energy.is_finite() && energy < 100.0);
            }
        }
    }

    #[test]
    fn vbap_3d_hull_preserves_lr_symmetry_on_7_1_4() {
        let config = get_speaker_config("7.1.4").unwrap();
        let physical: Vec<(usize, [f32; 3])> = config
            .speakers
            .iter()
            .filter(|s| !s.is_lfe)
            .map(|s| (s.channel, s.to_cartesian()))
            .collect();
        let hull = Vbap3dHull::new(&physical);
        // Test upper, ear-level, and lower-hemisphere mirrored directions.
        for &(x, y, z) in &[
            (0.35_f64, 0.55, 0.75),
            (0.45, -0.45, 0.77),
            (0.5, 0.6, -0.62),
            (0.0, 0.0, 1.0),
        ] {
            let norm = (x * x + y * y + z * z).sqrt();
            let left_dir = [x / norm, y / norm, z / norm];
            let right_dir = [-x / norm, y / norm, z / norm];
            let mut gl = vec![0.0_f64; config.total_channels];
            let mut gr = vec![0.0_f64; config.total_channels];
            hull.pan(left_dir, &mut gl);
            hull.pan(right_dir, &mut gr);
            // Match each speaker with its L/R mirror by negated azimuth.
            for sp in config.speakers.iter().filter(|s| !s.is_lfe) {
                if let Some(mirror) = config.speakers.iter().find(|m| {
                    !m.is_lfe
                        && (m.azimuth + sp.azimuth).abs() < 1e-3
                        && (m.elevation - sp.elevation).abs() < 1e-3
                }) {
                    assert!(
                        (gl[sp.channel] - gr[mirror.channel]).abs() < 1e-9,
                        "L/R asymmetry at ({x},{y},{z}) for {} vs {}: {} != {}",
                        sp.label,
                        mirror.label,
                        gl[sp.channel],
                        gr[mirror.channel]
                    );
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "decode_matrix_aud133_tests.rs"]
mod aud133_tests;

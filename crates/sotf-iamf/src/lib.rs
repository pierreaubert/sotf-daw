// ============================================================================
// Pure Rust IAMF (Immersive Audio Model and Formats) Decoder
// ============================================================================
//
// Implements IAMF v1.1.0 bitstream parsing and rendering.
// No C/C++ dependencies — reuses SotF's Ambisonics decoder and speaker configs.

pub mod codec;
mod descriptors;
pub mod mixer;
pub mod renderer;
mod temporal;
pub use symphonia_iamf_core::{error, types};
pub mod obu {
    pub use symphonia_iamf_core::obu::{BitReader, bitreader};
    pub mod parser {
        pub use crate::descriptors::{parse_codec_config, parse_descriptors};
        pub use crate::temporal::{
            parse_temporal_unit_with_kinds, read_obu_header as parse_obu_header,
        };
        pub use symphonia_iamf_core::obu::parser::*;

        /// Parse one temporal unit without element-specific parameter definitions.
        ///
        /// # Errors
        /// Returns an error for invalid framing or end of stream.
        pub fn parse_temporal_unit(data: &[u8]) -> crate::error::IamfResult<(TemporalUnit, usize)> {
            parse_temporal_unit_with_kinds(
                data,
                &std::collections::HashMap::new(),
                &std::collections::HashMap::new(),
            )
        }
    }
    pub use parser::{ObuHeader, ObuType, parse_descriptors, parse_temporal_unit};
}

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use error::{IamfError, IamfResult};
use mixer::MixState;
use obu::parser::{IamfDescriptors, parse_descriptors};
use renderer::ElementRenderer;
use temporal::parse_temporal_unit_with_substreams;
use types::*;

use sotf_host::speaker_config::{SpeakerConfig, get_speaker_config};

/// Maximum encoded IAMF stream size accepted by [`IamfDecoder::open`].
pub const DEFAULT_MAX_IAMF_BYTES: usize = 256 * 1024 * 1024;

/// Main IAMF decoder.
///
/// Parses IAMF bitstream, decodes substreams, renders to target speaker layout.
/// Element render buffers are reused. Substream decoding allocates PCM buffers.
pub struct IamfDecoder {
    /// Raw IAMF data
    data: Vec<u8>,
    /// Parsed descriptor section
    descriptors: IamfDescriptors,
    /// Byte offset where temporal units begin
    temporal_offset: usize,
    /// Current read position in the data
    position: usize,
    /// Selected mix presentation index
    selected_mix: usize,
    /// Output layout
    output_layout: &'static SpeakerConfig,
    presentation: PresentationDecoder,
    declared_substreams: HashSet<u32>,
    mix_state: MixState,
    /// Output spec
    spec: IamfSpec,
    /// Whether we've reached end of stream
    eof: bool,
    /// Frame position (in PCM frames from start)
    frame_position: u64,

    // -- Pre-allocated decode buffers (avoid per-call heap allocations) --
    /// Per-substream decoded PCM scratch slots (indexed by substream ID).
    /// `None` = not yet decoded this temporal unit.
    decoded_bufs: Vec<Option<Vec<f32>>>,
    /// Per-element render output buffer (parallel to `renderers`).
    element_out_bufs: Vec<Vec<f32>>,
}

#[expect(
    clippy::missing_fields_in_debug,
    reason = "Debug intentionally reports only selection, spec, EOF, and frame position; stream bytes, descriptors, and scratch buffers are omitted to keep logs compact"
)]
impl std::fmt::Debug for IamfDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IamfDecoder")
            .field("selected_mix", &self.selected_mix)
            .field("spec", &self.spec)
            .field("eof", &self.eof)
            .field("frame_position", &self.frame_position)
            .finish()
    }
}

/// Collect per-frame scalable parameters for one element from a temporal
/// unit's parameter blocks: the last `DemixingInfo` subblock's `dmixp_mode`
/// (§3.8.2), and recon-gain (flag-bit, linear-gain) pairs flattened across
/// the block's layers with later layers winning per bit (§3.8.3).
fn scalable_params_for(
    element: &AudioElement,
    blocks: &[ParameterBlock],
) -> renderer::scalable::ScalableFrameParams {
    let mut out = renderer::scalable::ScalableFrameParams::default();
    for def in &element.parameter_definitions {
        for pb in blocks.iter().filter(|b| b.parameter_id == def.parameter_id) {
            match def.parameter_kind {
                ParameterDataKind::DemixingInfo => {
                    for sb in &pb.subblocks {
                        if let ParameterData::DemixingInfo { dmixp_mode } = &sb.param_data {
                            out.dmix_mode = Some(*dmixp_mode);
                        }
                    }
                }
                ParameterDataKind::ReconGain => {
                    for sb in &pb.subblocks {
                        if let ParameterData::ReconGain { layers } = &sb.param_data {
                            if out.recon_layers.len() < layers.len() {
                                out.recon_layers.resize_with(layers.len(), Vec::new);
                            }
                            for (layer_idx, layer_opt) in layers.iter().enumerate() {
                                let Some(layer) = layer_opt else {
                                    continue;
                                };
                                let dst = &mut out.recon_layers[layer_idx];
                                dst.clear();
                                // Gains parallel the set flag bits in bit order.
                                let mut gi = 0;
                                for bit in 0..12u32 {
                                    if layer.flags & (1 << bit) != 0 {
                                        if let Some(&gain) = layer.gains.get(gi) {
                                            dst.push((bit, gain));
                                        }
                                        gi += 1;
                                    }
                                }
                            }
                        }
                    }
                }
                ParameterDataKind::MixGain => {}
            }
        }
    }
    out
}

/// Build one substream decoder per substream of an element, deriving the
/// per-substream channel count from the element config (first
/// `coupled_substream_count` substreams are stereo pairs).
fn build_substream_decoders(
    element: &AudioElement,
    codec_config: &CodecConfig,
) -> IamfResult<Vec<Box<dyn codec::SubstreamDecoder>>> {
    let mut decoders = Vec::with_capacity(element.substream_ids.len());
    let mut add_group = |count: u8, coupled: u8| -> IamfResult<()> {
        if coupled > count || decoders.len() + usize::from(count) > element.substream_ids.len() {
            return Err(IamfError::ParseError(format!(
                "Invalid substream counts for element {}",
                element.audio_element_id
            )));
        }
        for index in 0..count {
            decoders.push(codec::create_substream_decoder(
                codec_config.codec_id,
                if index < coupled { 2 } else { 1 },
                codec_config.bit_depth,
                codec_config.sample_rate,
                &codec_config.decoder_config,
            )?);
        }
        Ok(())
    };
    match &element.element_config {
        ElementConfig::Channel(config) => {
            for layer in &config.layers {
                add_group(layer.substream_count, layer.coupled_substream_count)?;
            }
        }
        ElementConfig::Scene(config) => {
            add_group(config.substream_count, config.coupled_substream_count)?;
        }
    }
    if decoders.len() != element.substream_ids.len() {
        return Err(IamfError::ParseError(format!(
            "Incomplete substream mapping for element {}",
            element.audio_element_id
        )));
    }
    Ok(decoders)
}

struct PresentationDecoder {
    renderers: Vec<Box<dyn ElementRenderer>>,
    decoders: Vec<Box<dyn codec::SubstreamDecoder>>,
    slots: HashMap<u32, usize>,
    element_stream_counts: Vec<usize>,
    sample_rate: u32,
    bit_depth: u16,
    frames_per_unit: u32,
}

impl PresentationDecoder {
    fn new(
        descriptors: &IamfDescriptors,
        mix: &SubMix,
        output: &'static SpeakerConfig,
    ) -> IamfResult<Self> {
        let mut renderers = Vec::new();
        let mut decoders = Vec::new();
        let mut slots = HashMap::new();
        let mut element_stream_counts = Vec::new();
        let mut format = None;
        let mut bit_depth = 0;
        for config in &mix.element_mix_configs {
            let element = descriptors
                .audio_elements
                .iter()
                .find(|element| element.audio_element_id == config.audio_element_id)
                .ok_or(IamfError::UnknownAudioElement(config.audio_element_id))?;
            let codec = descriptors
                .codec_configs
                .iter()
                .find(|codec| codec.codec_config_id == element.codec_config_id)
                .ok_or(IamfError::UnknownCodecConfig(element.codec_config_id))?;
            let timing = (codec.sample_rate, codec.num_samples_per_frame);
            if format.get_or_insert(timing) != &timing {
                return Err(IamfError::ParseError(
                    "Cannot mix IAMF elements with different frame sizes or sample rates".into(),
                ));
            }
            bit_depth = bit_depth.max(codec.bit_depth);
            renderers.push(renderer::create_renderer(element, codec, output)?);
            for (id, decoder) in element
                .substream_ids
                .iter()
                .zip(build_substream_decoders(element, codec)?)
            {
                if slots.insert(*id, decoders.len()).is_some() {
                    return Err(IamfError::ParseError(format!(
                        "Substream {id} occurs twice in a presentation"
                    )));
                }
                decoders.push(decoder);
            }
            element_stream_counts.push(element.substream_ids.len());
        }
        let (sample_rate, frames_per_unit) = format
            .ok_or_else(|| IamfError::ParseError("IAMF sub-mix has no audio elements".into()))?;
        Ok(Self {
            renderers,
            decoders,
            slots,
            element_stream_counts,
            sample_rate,
            bit_depth,
            frames_per_unit,
        })
    }
}

impl IamfDecoder {
    /// Open an IAMF stream from a reader.
    pub fn open<R: Read + Seek>(reader: R) -> IamfResult<Self> {
        Self::open_with_max_bytes(reader, DEFAULT_MAX_IAMF_BYTES)
    }

    /// Open an IAMF stream with a caller-selected encoded-input budget.
    ///
    /// This decoder retains the encoded stream for seeking, so callers should
    /// choose a budget that also fits their memory limits.
    pub fn open_with_max_bytes<R: Read + Seek>(reader: R, max_bytes: usize) -> IamfResult<Self> {
        let read_limit = max_bytes
            .checked_add(1)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| IamfError::ParseError("Invalid IAMF input size limit".into()))?;
        let mut data = Vec::new();
        reader.take(read_limit).read_to_end(&mut data)?;
        if data.len() > max_bytes {
            return Err(IamfError::ParseError(
                "IAMF input exceeds the configured size limit".into(),
            ));
        }

        let (descriptors, temporal_offset) = parse_descriptors(&data)?;

        if descriptors.mix_presentations.is_empty() {
            return Err(IamfError::NoMixPresentations);
        }

        // Select first mix presentation by default
        let selected_mix = 0;
        let mix = &descriptors.mix_presentations[selected_mix];
        let sub_mix = mix.sub_mixes.first().ok_or(IamfError::NoMixPresentations)?;

        // Determine output layout
        let layout_id = sub_mix
            .output_layout
            .to_speaker_config_id()
            .unwrap_or("2.0");
        let output_layout = get_speaker_config(layout_id).ok_or_else(|| {
            IamfError::ParseError(format!("No SotF config for layout {layout_id}"))
        })?;

        let mut declared_substreams = HashSet::new();
        for &id in descriptors
            .audio_elements
            .iter()
            .flat_map(|element| &element.substream_ids)
        {
            if !declared_substreams.insert(id) {
                return Err(IamfError::ParseError(format!(
                    "Duplicate IAMF substream ID {id}"
                )));
            }
        }
        let presentation = PresentationDecoder::new(&descriptors, sub_mix, output_layout)?;

        let mut mix_state = MixState::from_sub_mix(sub_mix);
        mix_state.output_channels = output_layout.total_channels;

        let spec = IamfSpec {
            primary_profile: descriptors.primary_profile,
            sample_rate: presentation.sample_rate,
            bit_depth: presentation.bit_depth,
            num_samples_per_frame: presentation.frames_per_unit,
            output_channels: output_layout.total_channels as u16,
            output_layout: sub_mix.output_layout,
        };

        // Pre-allocate decode scratch buffers (bounded to prevent OOM DoS on crafted headers).
        const MAX_IAMF_SAMPLES_PER_FRAME: usize = 65_536;
        let num_decoders = presentation.decoders.len();
        let frames_per_block = spec.num_samples_per_frame as usize;
        if frames_per_block > MAX_IAMF_SAMPLES_PER_FRAME {
            return Err(IamfError::ParseError(format!(
                "num_samples_per_frame {frames_per_block} exceeds maximum {MAX_IAMF_SAMPLES_PER_FRAME}"
            )));
        }
        let out_ch = output_layout.total_channels;
        let out_buf_len = frames_per_block.checked_mul(out_ch).ok_or_else(|| {
            IamfError::ParseError("IAMF output buffer size overflow".to_string())
        })?;

        let decoded_bufs: Vec<Option<Vec<f32>>> = (0..num_decoders).map(|_| None).collect();
        let element_out_bufs: Vec<Vec<f32>> = (0..presentation.renderers.len())
            .map(|_| vec![0.0_f32; out_buf_len])
            .collect();

        Ok(Self {
            data,
            descriptors,
            temporal_offset,
            position: temporal_offset,
            selected_mix,
            output_layout,
            presentation,
            declared_substreams,
            mix_state,
            spec,
            eof: false,
            frame_position: 0,
            decoded_bufs,
            element_out_bufs,
        })
    }

    /// Get the IAMF stream specification.
    #[must_use]
    pub fn spec(&self) -> &IamfSpec {
        &self.spec
    }

    /// Get all mix presentations.
    #[must_use]
    pub fn mix_presentations(&self) -> &[MixPresentation] {
        &self.descriptors.mix_presentations
    }

    /// Get all audio elements.
    #[must_use]
    pub fn audio_elements(&self) -> &[AudioElement] {
        &self.descriptors.audio_elements
    }

    /// Select a mix presentation by index.
    pub fn select_mix_presentation(&mut self, index: usize) -> IamfResult<()> {
        if index >= self.descriptors.mix_presentations.len() {
            return Err(IamfError::UnknownMixPresentation(index as u32));
        }
        let sub_mix = self.descriptors.mix_presentations[index]
            .sub_mixes
            .first()
            .ok_or(IamfError::NoMixPresentations)?;
        let presentation =
            PresentationDecoder::new(&self.descriptors, sub_mix, self.output_layout)?;
        let mut mix_state = MixState::from_sub_mix(sub_mix);
        mix_state.output_channels = self.output_layout.total_channels;
        self.spec.sample_rate = presentation.sample_rate;
        self.spec.num_samples_per_frame = presentation.frames_per_unit;
        self.spec.bit_depth = presentation.bit_depth;
        self.selected_mix = index;
        self.presentation = presentation;
        self.mix_state = mix_state;
        self.reallocate_buffers();
        Ok(())
    }

    /// Set the output speaker layout.
    pub fn set_output_layout(&mut self, layout_id: &str) -> IamfResult<()> {
        let config = get_speaker_config(layout_id)
            .ok_or_else(|| IamfError::ParseError(format!("Unknown layout: {layout_id}")))?;
        // Build replacements before committing the requested output layout.
        let sub_mix = self.descriptors.mix_presentations[self.selected_mix]
            .sub_mixes
            .first()
            .ok_or(IamfError::NoMixPresentations)?;
        self.presentation = PresentationDecoder::new(&self.descriptors, sub_mix, config)?;
        self.output_layout = config;
        self.mix_state.output_channels = config.total_channels;
        self.reallocate_buffers();

        self.spec.output_channels = config.total_channels as u16;
        Ok(())
    }

    fn reallocate_buffers(&mut self) {
        let frames = self.spec.num_samples_per_frame as usize;
        let out_ch = self.output_layout.total_channels;
        let out_buf_len = frames * out_ch;

        self.decoded_bufs
            .resize_with(self.presentation.decoders.len(), || None);
        self.element_out_bufs
            .resize_with(self.presentation.renderers.len(), || vec![0.0; out_buf_len]);
        for buf in &mut self.element_out_bufs {
            buf.resize(out_buf_len, 0.0);
        }
    }

    /// Decode the next temporal unit into the output buffer.
    /// Returns the number of PCM frames written.
    ///
    /// Size `output` for `num_samples_per_frame × output_channels`
    /// samples; codecs whose config declares 0 (LPCM) size each unit from
    /// the payload, so pass a generously sized buffer for those streams.
    pub fn decode_next(&mut self, output: &mut [f32]) -> IamfResult<usize> {
        self.decode_unit(|len| {
            output
                .get_mut(..len)
                .ok_or_else(|| IamfError::ParseError("Output buffer too small".into()))
        })
    }

    /// Decode one temporal unit, resizing the destination to its actual PCM length.
    /// Returns the number of frames and retains the allocation for later calls.
    ///
    /// # Errors
    /// Returns an empty destination on end of stream or a decoding error.
    pub fn decode_next_into(&mut self, output: &mut Vec<f32>) -> IamfResult<usize> {
        let channels = self.output_layout.total_channels;
        let buffer = &mut *output;
        let result = self.decode_unit(move |len| {
            buffer.resize(len, 0.0);
            Ok(buffer.as_mut_slice())
        });
        output.truncate(result.as_ref().copied().unwrap_or_default() * channels);
        result
    }

    fn decode_unit<'a>(
        &mut self,
        destination: impl FnOnce(usize) -> IamfResult<&'a mut [f32]>,
    ) -> IamfResult<usize> {
        if self.eof || self.position >= self.data.len() {
            return Err(IamfError::EndOfStream);
        }

        let remaining = &self.data[self.position..];
        let specs = self.descriptors.parameter_specs();
        let recon = self.descriptors.recon_layouts();
        let (temporal_unit, consumed) = parse_temporal_unit_with_substreams(
            remaining,
            &specs,
            &recon,
            &self.declared_substreams,
        )?;
        self.position += consumed;

        // Apply parameter blocks
        let mix = &self.descriptors.mix_presentations[self.selected_mix];
        if let Some(sub_mix) = mix.sub_mixes.first() {
            for pb in &temporal_unit.parameter_blocks {
                self.mix_state.apply_parameter_block(pb, sub_mix);
            }
        }

        let out_ch = self.output_layout.total_channels;

        // Reset decoded buffer slots (no allocation — just sets Options to None)
        self.decoded_bufs.fill(None);

        // Decode substream audio frames into pre-allocated slots
        for frame_obu in &temporal_unit.audio_frames {
            if let Some(&slot) = self.presentation.slots.get(&frame_obu.substream_id) {
                let pcm = self.presentation.decoders[slot].decode_frame(&frame_obu.payload)?;
                self.decoded_bufs[slot] = Some(pcm);
            }
        }

        // Frame count for this unit: the codec config value, or — for
        // configs that declare 0 (LPCM, whose frame size rides with the
        // payload) — derived from the decoded substreams.
        let frames_per_block = if self.spec.num_samples_per_frame != 0 {
            self.spec.num_samples_per_frame as usize
        } else {
            self.decoded_bufs
                .iter()
                .zip(self.presentation.decoders.iter()).find_map(|(slot, dec)| {
                    slot.as_ref().map(|pcm| pcm.len() / dec.channels().max(1))
                })
                .unwrap_or(0)
        };

        // Render each element with only its own substreams.
        // Use `take()` instead of `clone()` — each substream belongs to exactly
        // one element, so we can move the decoded data without copying.
        let num_elements = self.presentation.renderers.len();
        let mut slots = self.decoded_bufs.iter_mut();
        for elem_idx in 0..num_elements {
            let elem_pcm: Vec<_> = slots
                .by_ref()
                .take(self.presentation.element_stream_counts[elem_idx])
                .map(|slot| slot.take().unwrap_or_default())
                .collect();

            // Push this temporal unit's DemixingInfo/ReconGain blocks for
            // the element so the scalable pipeline uses current modes and
            // gains (§3.8.2/§3.8.3). Scene and single-layer renderers
            // ignore them via the default trait method.
            let params = {
                let mix = &self.descriptors.mix_presentations[self.selected_mix];
                mix.sub_mixes
                    .first()
                    .and_then(|sub_mix| sub_mix.element_mix_configs.get(elem_idx))
                    .and_then(|emc| {
                        self.descriptors
                            .audio_elements
                            .iter()
                            .find(|ae| ae.audio_element_id == emc.audio_element_id)
                    })
                    .map_or_default(|element| scalable_params_for(element, &temporal_unit.parameter_blocks))
            };
            self.presentation.renderers[elem_idx].set_frame_params(params);

            // Reuse pre-allocated output buffer, growing it when a
            // variable-size unit (LPCM) exceeds the initial allocation.
            let elem_out = &mut self.element_out_bufs[elem_idx];
            let out_len = frames_per_block * out_ch;
            if elem_out.len() < out_len {
                elem_out.resize(out_len, 0.0);
            }
            elem_out[..out_len].fill(0.0);
            self.presentation.renderers[elem_idx].render(
                &elem_pcm,
                &mut elem_out[..out_len],
                frames_per_block,
            )?;
        }

        // Mix elements using pre-allocated element output buffers
        let out_frames = frames_per_block;
        let out_len = out_frames * out_ch;
        let output = destination(out_len)?;

        self.mix_state
            .mix_from_bufs(&self.element_out_bufs, output, out_frames)?;

        // Apply trimming
        let trim_start = temporal_unit
            .audio_frames
            .first()
            .map_or(0, |f| f.samples_to_trim_start as usize);
        let trim_end = temporal_unit
            .audio_frames
            .first()
            .map_or(0, |f| f.samples_to_trim_end as usize);

        let actual_frames = out_frames
            .saturating_sub(trim_start)
            .saturating_sub(trim_end);

        // Shift output if trimming from start
        if trim_start > 0 && actual_frames > 0 {
            let src_start = trim_start * out_ch;
            let copy_len = actual_frames * out_ch;
            output.copy_within(src_start..src_start + copy_len, 0);
        }

        self.frame_position += actual_frames as u64;

        if self.position >= self.data.len() {
            self.eof = true;
        }

        Ok(actual_frames)
    }

    /// Seek to a frame position.
    ///
    /// Currently only seeking to the start (position 0) is supported.
    /// IAMF seeking to arbitrary positions requires scanning temporal
    /// delimiters from the beginning of the stream.
    pub fn seek(&mut self, frame_position: u64) -> IamfResult<()> {
        if frame_position != 0 {
            return Err(IamfError::SeekError(format!(
                "IAMF seeking only supports position 0, got {frame_position}"
            )));
        }

        self.position = self.temporal_offset;
        self.frame_position = 0;
        self.eof = false;

        // Reset all substream decoders
        for decoder in &mut self.presentation.decoders {
            decoder.reset();
        }

        // Reset renderer reconstruction state (moving averages, wIdx,
        // pending params) and mix gains to sub-mix defaults.
        for renderer in &mut self.presentation.renderers {
            renderer.reset_state();
        }
        let mix = &self.descriptors.mix_presentations[self.selected_mix];
        if let Some(sub_mix) = mix.sub_mixes.first() {
            self.mix_state = MixState::from_sub_mix(sub_mix);
            self.mix_state.output_channels = self.output_layout.total_channels;
        }

        Ok(())
    }

    /// Get current position in frames.
    #[must_use]
    pub fn position(&self) -> u64 {
        self.frame_position
    }

    /// Check if end of stream reached.
    #[must_use]
    pub fn is_eof(&self) -> bool {
        self.eof
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::symphonia::{TEST_AAC_FRAME0, TEST_ASC, TEST_FLAC_FRAME0, TEST_STREAMINFO};

    #[test]
    fn open_with_limit_stops_reading_an_endless_source() {
        struct EndlessReader {
            bytes_read: usize,
        }

        impl Read for EndlessReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                buf.fill(0);
                self.bytes_read += buf.len();
                Ok(buf.len())
            }
        }

        impl Seek for EndlessReader {
            fn seek(&mut self, _pos: std::io::SeekFrom) -> std::io::Result<u64> {
                Ok(0)
            }
        }

        let mut source = EndlessReader { bytes_read: 0 };
        let result = IamfDecoder::open_with_max_bytes(&mut source, 16);
        assert!(matches!(result, Err(IamfError::ParseError(_))));
        assert_eq!(source.bytes_read, 17);
    }

    fn leb(mut v: u32) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
        out
    }

    fn h(hex: &str) -> Vec<u8> {
        hex.as_bytes()
            .chunks(2)
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect()
    }

    /// Frame one OBU: `type << 3`, no trimming/extension flags.
    fn obu(ty: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![ty << 3];
        out.extend(leb(payload.len() as u32));
        out.extend_from_slice(payload);
        out
    }

    fn mix_gain_config(parameter_id: u32, default_db_q78: i16) -> Vec<u8> {
        let mut out = leb(parameter_id);
        out.extend(leb(48000)); // parameter_rate
        out.push(0x80); // param_definition_mode = 1 (no durations)
        out.extend_from_slice(&default_db_q78.to_be_bytes());
        out
    }

    fn sub_mix(element_gain_q78: i16, elem_param: u32, out_param: u32) -> Vec<u8> {
        let mut sm = leb(1); // num_audio_elements
        sm.extend(leb(0)); // audio_element_id
        sm.push(0x00); // headphones rendering mode
        sm.extend(leb(0)); // rendering extension size
        sm.extend(mix_gain_config(elem_param, element_gain_q78));
        sm.extend(mix_gain_config(out_param, 0));
        sm.extend(leb(1)); // num_layouts
        sm.push(0x80); // type 2 (loudspeakers) + sound system 0 (stereo)
        sm.extend_from_slice(&[0x00, 0xE9, 0x00, 0xFF, 0x00]); // loudness
        sm
    }

    /// Descriptor section for one single-layer element over codec `codec_id`
    /// with raw `decoder_config` bytes, mixed stereo at unity gain.
    fn descriptors(
        codec_id: [u8; 4],
        num_samples_per_frame: u32,
        decoder_config: &[u8],
        layer_bytes: [u8; 3],
    ) -> Vec<u8> {
        let mut stream = Vec::new();
        // Sequence header.
        stream.extend(obu(31, &[b'i', b'a', b'm', b'f', 0, 0]));
        // Codec config.
        let mut cc = leb(0);
        cc.extend_from_slice(&codec_id);
        cc.extend(leb(num_samples_per_frame));
        cc.extend_from_slice(&0i16.to_be_bytes()); // audio_roll_distance
        cc.extend_from_slice(decoder_config);
        stream.extend(obu(0, &cc));
        // Audio element: id 0, channel type, codec 0, one substream, no
        // parameter definitions, one layer.
        let mut ae = leb(0);
        ae.push(0x00); // element_type = channel (3 MSB bits)
        ae.extend(leb(0)); // codec_config_id
        ae.extend(leb(1)); // num_substreams
        ae.extend(leb(0)); // substream id 0
        ae.extend(leb(0)); // num_parameters
        ae.push(0x20); // num_layers = 1 (3 MSB bits)
        ae.extend_from_slice(&layer_bytes);
        stream.extend(obu(1, &ae));
        // Mix presentation: id 0, no labels, one stereo sub-mix at unity.
        let mut mp = leb(0);
        mp.extend(leb(0)); // count_label
        mp.extend(leb(1)); // num_sub_mixes
        mp.extend(sub_mix(0, 10, 11));
        stream.extend(obu(2, &mp));
        stream
    }

    /// Second mix presentation (id 1) over the same element with a -6 dB
    /// element default gain, for switch tests.
    fn second_mix_obu() -> Vec<u8> {
        let mut mp = leb(1);
        mp.extend(leb(0)); // count_label
        mp.extend(leb(1)); // num_sub_mixes
        mp.extend(sub_mix(-6 * 256, 12, 13));
        obu(2, &mp)
    }

    fn temporal_unit(frame_payload: &[u8]) -> Vec<u8> {
        let mut tu = obu(4, &[]); // temporal delimiter
        let mut af = leb(0); // substream id 0
        af.extend_from_slice(frame_payload);
        tu.extend(obu(5, &af));
        tu
    }

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
    }

    #[test]
    fn each_scalable_layer_starts_with_its_own_coupled_substreams() {
        let bytes = [0, 0, 0, 4, 9, 7, 1, 4, 0, 0x40, 0x10, 1, 1, 0x20, 3, 1];
        let element = obu::parser::parse_audio_element(&bytes).unwrap();
        let codec = obu::parser::parse_codec_config(&h("006970636d02000001100000bb80")).unwrap();
        let decoders = build_substream_decoders(&element, &codec).unwrap();
        assert_eq!(
            decoders
                .iter()
                .map(|decoder| decoder.channels())
                .collect::<Vec<_>>(),
            [2, 2, 1, 1]
        );
    }

    #[test]
    fn aac_declares_its_own_sample_rate() {
        let config = h("04114015000000000000000000000005021210");
        let bytes = descriptors(*b"mp4a", 1024, &config, [0x10, 0x01, 0x01]);
        let decoder = IamfDecoder::open(std::io::Cursor::new(bytes)).unwrap();
        assert_eq!(decoder.spec().sample_rate, 44_100);
    }

    #[test]
    fn end_to_end_aac_stereo_frame() {
        // ISO/IEC 14496-1 DecoderConfigDescriptor from AOMedia test_000076.
        let config = h("04114015000000000000000000000005021190");
        let mut bytes = descriptors(*b"mp4a", 1024, &config, [0x10, 0x01, 0x01]);
        bytes.extend(temporal_unit(&h(TEST_AAC_FRAME0)));

        let mut dec = IamfDecoder::open(std::io::Cursor::new(bytes)).expect("open AAC stream");
        let mut out = vec![0.0f32; 2048];
        let n = dec.decode_next(&mut out).expect("decode AAC frame");
        assert_eq!(n, 1024);
        assert_eq!(dec.position(), 1024);
        assert!(dec.is_eof());
        // Priming frame: near silence (verified against ffmpeg decode).
        let rms = (out.iter().map(|x| x * x).sum::<f32>() / out.len() as f32).sqrt();
        assert!(rms < 0.01, "rms {rms}");
        assert!(out.iter().all(|x| x.abs() < 0.05));
        // Stream exhausted after the single temporal unit.
        assert!(dec.decode_next(&mut out).is_err());
    }

    #[test]
    fn end_to_end_flac_mono_frame() {
        // Spec-form decoder config: 4-byte metadata-block header
        // (last + STREAMINFO type + 34-byte length) + STREAMINFO.
        let mut config = vec![0x80, 0x00, 0x00, 0x22];
        config.extend(h(TEST_STREAMINFO));
        let mut bytes = descriptors(*b"fLaC", 32, &config, [0x00, 0x01, 0x00]);
        bytes.extend(temporal_unit(&h(TEST_FLAC_FRAME0)));

        let mut dec = IamfDecoder::open(std::io::Cursor::new(bytes)).expect("open FLAC stream");
        let mut out = vec![0.0f32; 64];
        let n = dec.decode_next(&mut out).expect("decode FLAC frame");
        assert_eq!(n, 32);
        // Mono routes to the left channel; right stays silent.
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        let right: Vec<f32> = out.iter().skip(1).step_by(2).copied().collect();
        assert!(right.iter().all(|x| *x == 0.0));
        // Bit-exact lossless spot checks (verified against ffmpeg decode).
        assert_eq!(left[0], 0.0);
        assert!((left[5] - 0.035_461_426).abs() < 1e-9);
        assert!((left[15] - 0.095_031_74).abs() < 1e-9);
        assert!((left[31] - 0.122_100_83).abs() < 1e-9);
    }

    #[test]
    fn mix_switch_rebuilds_state() {
        let mut bytes = descriptors(*b"mp4a", 1024, &h(TEST_ASC), [0x10, 0x01, 0x01]);
        bytes.extend(second_mix_obu());
        bytes.extend(temporal_unit(&h(TEST_AAC_FRAME0)));

        let mut dec = IamfDecoder::open(std::io::Cursor::new(bytes)).expect("open two-mix stream");
        assert_eq!(dec.mix_presentations().len(), 2);

        let mut out = vec![0.0f32; 2048];
        dec.decode_next(&mut out).expect("decode mix 0");
        let rms0 = rms(&out);

        dec.select_mix_presentation(1).expect("switch");
        dec.seek(0).expect("rewind");
        dec.decode_next(&mut out).expect("decode mix 1");
        let rms1 = rms(&out);

        // Mix 1 defaults the element to -6 dB: identical input samples at
        // ~half amplitude proves the switch took effect.
        assert!((rms1 / rms0 - 0.501_187).abs() < 1e-3);

        // Unknown index is an error.
        assert!(dec.select_mix_presentation(7).is_err());
    }

    #[test]
    fn test_iamf_spec_default() {
        let spec = IamfSpec {
            primary_profile: 0,
            sample_rate: 48000,
            bit_depth: 16,
            num_samples_per_frame: 960,
            output_channels: 2,
            output_layout: IamfChannelLayout::Stereo,
        };
        assert_eq!(spec.sample_rate, 48000);
        assert_eq!(spec.output_channels, 2);
    }
}

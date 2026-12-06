use crate::codec::symphonia::aac_lc_config;
use crate::error::{IamfError, IamfResult};
use crate::temporal::read_obu_header_raw;
use crate::types::{CodecConfig, CodecId};
use symphonia_common::mpeg::formats::{ClassTag, read_object_descriptor_header};
use symphonia_core::io::BufReader;
use symphonia_iamf_core::obu::parser::{
    self, IamfDescriptors, ObuType, parse_audio_element, parse_mix_presentation,
    parse_sequence_header, read_leb128,
};

fn aac_descriptor(bytes: &[u8], expected: ClassTag) -> IamfResult<&[u8]> {
    let mut reader = BufReader::new(bytes);
    let (tag, len) = read_object_descriptor_header(&mut reader)
        .map_err(|e| IamfError::CodecError(format!("Invalid AAC descriptor: {e}")))?;
    if tag != expected {
        return Err(IamfError::CodecError(format!(
            "Expected AAC {expected:?}, found {tag:?}"
        )));
    }
    // The four-byte ISO expandable length holds at most 28 bits.
    Ok(reader.read_buf_bytes_ref(len as usize)?)
}

/// Parse the codec descriptor and retain the initialization bytes each decoder needs.
///
/// # Errors
/// Returns an error for a malformed descriptor or an unsupported format.
pub fn parse_codec_config(data: &[u8]) -> IamfResult<CodecConfig> {
    let mut config = parser::parse_codec_config(data)?;
    match config.codec_id {
        CodecId::Lpcm => {
            // The shared parser validated the six-byte LPCM configuration but
            // retained only the bytes after it. Recover the original format flags.
            let (_, id_len) = read_leb128(data)?;
            let after_fourcc = &data[id_len + 4..];
            let (_, count_len) = read_leb128(after_fourcc)?;
            config.decoder_config = after_fourcc[count_len + 2..].to_vec();
        }
        CodecId::AacLc => {
            // Earlier SOTF streams also carried the bare AudioSpecificConfig.
            if config.decoder_config.first() == Some(&4) {
                let outer =
                    aac_descriptor(&config.decoder_config, ClassTag::DecoderConfigDescriptor)?;
                if outer.len() < 13 || outer[0] != 0x40 || outer[1] >> 1 != 0x0a {
                    return Err(IamfError::CodecError(
                        "Invalid IAMF AAC audio stream descriptor".into(),
                    ));
                }
                config.decoder_config =
                    aac_descriptor(&outer[13..], ClassTag::DecoderSpecificInfo)?.to_vec();
            }
            config.sample_rate = aac_lc_config(&config.decoder_config)?.sample_rate;
        }
        CodecId::Flac | CodecId::Opus => {}
    }
    Ok(config)
}

/// Parse the descriptor section and return the start offset of the temporal data.
///
/// # Errors
/// Returns an error for a missing sequence header or an invalid descriptor.
pub fn parse_descriptors(data: &[u8]) -> IamfResult<(IamfDescriptors, usize)> {
    let mut profiles = None;
    let mut codec_configs = Vec::new();
    let mut audio_elements = Vec::new();
    let mut mix_presentations = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let bytes = &data[pos..];
        let (raw_type, header, offset) = read_obu_header_raw(bytes)?;
        let end = offset + header.payload_size;
        if (24..=30).contains(&raw_type) {
            pos += end;
            continue;
        }
        let payload = &bytes[offset..end];
        match header.obu_type {
            ObuType::SequenceHeader => profiles = Some(parse_sequence_header(payload)?),
            ObuType::CodecConfig => codec_configs.push(parse_codec_config(payload)?),
            ObuType::AudioElement => audio_elements.push(parse_audio_element(payload)?),
            ObuType::MixPresentation => mix_presentations.push(parse_mix_presentation(payload)?),
            _ => break,
        }
        pos += end;
    }
    let (primary_profile, additional_profile) = profiles.ok_or(IamfError::InvalidMagic)?;
    Ok((
        IamfDescriptors {
            primary_profile,
            additional_profile,
            codec_configs,
            audio_elements,
            mix_presentations,
        },
        pos,
    ))
}

//! IAMF temporal-unit framing and bounded OBU header parsing.

use crate::error::{IamfError, IamfResult};
use crate::obu::parser::{
    ObuHeader, ObuType, TemporalUnit, parse_parameter_block_with_specs, read_leb128,
};
use crate::types::{AudioFrameObu, ParameterBlockSpec, ParameterDataKind, ReconGainLayout};
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;

fn read_u32(data: &[u8], pos: &mut usize) -> IamfResult<u32> {
    let (value, length) = read_leb128(&data[*pos..])?;
    if length > 8 {
        return Err(IamfError::ParseError(
            "IAMF leb128 exceeds eight bytes".into(),
        ));
    }
    *pos += length;
    u32::try_from(value).map_err(|_| IamfError::ParseError("IAMF leb128 exceeds u32".into()))
}

/// Read an OBU header, accounting for optional fields inside `obu_size`.
/// The returned offset points to the payload and `payload_size` excludes all
/// trimming and extension fields.
///
/// # Errors
/// Returns an error for malformed, truncated, or reserved OBU headers.
pub fn read_obu_header(data: &[u8]) -> IamfResult<(ObuHeader, usize)> {
    let (raw_type, header, offset) = read_obu_header_raw(data)?;
    if (24..=30).contains(&raw_type) {
        return Err(IamfError::InvalidObuType(raw_type));
    }
    Ok((header, offset))
}

/// Read framing for any OBU, including reserved type IDs 24 through 30.
/// For a reserved ID, the enum field is a placeholder and must be ignored.
///
/// # Errors
/// Returns an error for malformed or truncated OBU headers.
pub fn read_obu_header_raw(data: &[u8]) -> IamfResult<(u8, ObuHeader, usize)> {
    let first = *data.first().ok_or(IamfError::EndOfStream)?;
    let raw_type = first >> 3;
    // Reserved OBUs have ordinary framing and may appear within a sequence.
    // The upstream enum cannot represent them; the placeholder stays private.
    let obu_type = if (24..=30).contains(&raw_type) {
        ObuType::TemporalDelimiter
    } else {
        ObuType::from_u8(raw_type)?
    };
    let mut prefix = 1;
    let declared = read_u32(data, &mut prefix)? as usize;
    let end = prefix
        .checked_add(declared)
        .ok_or_else(|| IamfError::ParseError("OBU size overflows address space".into()))?;
    if end > data.len() {
        return Err(IamfError::TruncatedObu {
            expected: end,
            available: data.len(),
        });
    }
    let body = &data[prefix..end];
    let mut pos = 0;
    let trimming_status = first & 2 != 0;
    let extension_flag = first & 1 != 0;
    let (trim_end, trim_start) = if trimming_status {
        (read_u32(body, &mut pos)?, read_u32(body, &mut pos)?)
    } else {
        (0, 0)
    };
    if extension_flag {
        let length = read_u32(body, &mut pos)? as usize;
        pos = pos
            .checked_add(length)
            .filter(|&end| end <= body.len())
            .ok_or_else(|| IamfError::ParseError("OBU extension exceeds declared size".into()))?;
    }
    Ok((
        raw_type,
        ObuHeader {
            obu_type,
            redundant_copy: first & 4 != 0,
            trimming_status,
            extension_flag,
            payload_size: body.len() - pos,
            trim_start,
            trim_end,
        },
        prefix + pos,
    ))
}

/// Parse one temporal unit, including streams without delimiter OBUs.
///
/// # Errors
/// Returns an error for malformed input or when no audio frames remain.
pub fn parse_temporal_unit_with_kinds<S: BuildHasher>(
    data: &[u8],
    parameter_kinds: &HashMap<u32, ParameterDataKind, S>,
    recon_layouts: &HashMap<u32, ReconGainLayout, S>,
) -> IamfResult<(TemporalUnit, usize)> {
    let specs: HashMap<u32, ParameterBlockSpec> = parameter_kinds
        .iter()
        .map(|(&id, &kind)| {
            (
                id,
                ParameterBlockSpec {
                    parameter_kind: kind,
                    param_definition_mode: true,
                    duration: 0,
                    constant_subblock_duration: 0,
                    subblock_durations: Vec::new(),
                },
            )
        })
        .collect();
    parse_temporal_unit(data, &specs, recon_layouts, None)
}

#[cfg(test)]
pub(crate) fn parse_temporal_unit_with_specs<S1: BuildHasher, S2: BuildHasher>(
    data: &[u8],
    parameter_specs: &HashMap<u32, ParameterBlockSpec, S1>,
    recon_layouts: &HashMap<u32, ReconGainLayout, S2>,
) -> IamfResult<(TemporalUnit, usize)> {
    parse_temporal_unit(data, parameter_specs, recon_layouts, None)
}

pub(crate) fn parse_temporal_unit_with_substreams<S1: BuildHasher, S2: BuildHasher>(
    data: &[u8],
    parameter_specs: &HashMap<u32, ParameterBlockSpec, S1>,
    recon_layouts: &HashMap<u32, ReconGainLayout, S2>,
    expected: &HashSet<u32>,
) -> IamfResult<(TemporalUnit, usize)> {
    parse_temporal_unit(data, parameter_specs, recon_layouts, Some(expected))
}

fn parse_temporal_unit<S1: BuildHasher, S2: BuildHasher>(
    data: &[u8],
    parameter_specs: &HashMap<u32, ParameterBlockSpec, S1>,
    recon_layouts: &HashMap<u32, ReconGainLayout, S2>,
    expected_ids: Option<&HashSet<u32>>,
) -> IamfResult<(TemporalUnit, usize)> {
    let mut position = 0;
    let mut audio_frames = Vec::new();
    let mut parameter_blocks = Vec::new();
    let mut seen_substreams = HashSet::new();
    let mut saw_delimiter = false;

    while position < data.len() {
        let (raw_type, header, header_size) = read_obu_header_raw(&data[position..])?;
        let payload_start = position + header_size;
        let payload_end = payload_start + header.payload_size;
        let payload = &data[payload_start..payload_end];
        if (24..=30).contains(&raw_type) {
            position = payload_end;
            continue;
        }
        match header.obu_type {
            ObuType::TemporalDelimiter => {
                if saw_delimiter || !audio_frames.is_empty() || !parameter_blocks.is_empty() {
                    break;
                }
                saw_delimiter = true;
            }
            ObuType::ParameterBlock => {
                // The profiles supported by IAMF v1.1 place all parameter
                // blocks before the audio frames of their temporal unit.
                if !audio_frames.is_empty() {
                    break;
                }
                parameter_blocks.push(parse_parameter_block_with_specs(
                    payload,
                    parameter_specs,
                    recon_layouts,
                )?);
            }
            ObuType::AudioFrame | ObuType::AudioFrameId(_) => {
                let (substream_id, frame_offset) = match header.obu_type {
                    ObuType::AudioFrame => {
                        let mut offset = 0;
                        let id = read_u32(payload, &mut offset)?;
                        (id, offset)
                    }
                    ObuType::AudioFrameId(id) => (u32::from(id), 0),
                    _ => unreachable!(),
                };
                if let Some(expected_ids) = expected_ids {
                    if !audio_frames.is_empty() && seen_substreams.len() == expected_ids.len() {
                        break;
                    }
                    if !expected_ids.contains(&substream_id) {
                        return Err(IamfError::ParseError(format!(
                            "unknown audio substream {substream_id}"
                        )));
                    }
                }
                if !seen_substreams.insert(substream_id) {
                    if expected_ids.is_some() {
                        return Err(IamfError::ParseError(format!(
                            "duplicate audio substream {substream_id} in incomplete temporal unit"
                        )));
                    }
                    break;
                }
                audio_frames.push(AudioFrameObu {
                    substream_id,
                    samples_to_trim_start: header.trim_start,
                    samples_to_trim_end: header.trim_end,
                    payload: payload[frame_offset..].to_vec(),
                });
            }
            _ => {}
        }
        position = payload_end;
    }

    if audio_frames.is_empty() && position >= data.len() {
        return Err(IamfError::EndOfStream);
    }
    if let Some(expected_ids) = expected_ids
        && !audio_frames.is_empty()
        && seen_substreams.len() != expected_ids.len()
    {
        return Err(IamfError::ParseError(
            "incomplete temporal unit: missing audio substreams".into(),
        ));
    }
    Ok((
        TemporalUnit {
            parameter_blocks,
            audio_frames,
        },
        position,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obu(kind: u8, flags: u8, body: &[u8]) -> Vec<u8> {
        assert!(body.len() < 128);
        let mut bytes = vec![(kind << 3) | flags, body.len() as u8];
        bytes.extend_from_slice(body);
        bytes
    }

    #[test]
    fn optional_fields_are_inside_declared_size() {
        let mut stream = obu(5, 3, &[2, 3, 2, 0xaa, 0xbb, 7, 0x44, 0x55]);
        stream.extend(obu(6, 0, &[0x66]));
        let (header, offset) = read_obu_header(&stream).unwrap();
        assert_eq!((header.trim_end, header.trim_start), (2, 3));
        assert_eq!((offset, header.payload_size), (7, 3));
        assert_eq!(
            &stream[offset..offset + header.payload_size],
            &[7, 0x44, 0x55]
        );
        let (_, next) = read_obu_header(&stream[offset + header.payload_size..]).unwrap();
        assert_eq!(next, 2);
        assert!(read_obu_header(&obu(5, 2, &[1])).is_err());
        assert!(read_obu_header(&obu(5, 1, &[3, 0xaa])).is_err());
        assert!(read_obu_header(&[5 << 3, 4, 0]).is_err());
    }

    #[test]
    fn groups_frames_and_parameter_blocks_without_delimiters() {
        let mut specs = HashMap::new();
        specs.insert(
            7,
            ParameterBlockSpec {
                parameter_kind: ParameterDataKind::DemixingInfo,
                param_definition_mode: true,
                duration: 0,
                constant_subblock_duration: 0,
                subblock_durations: Vec::new(),
            },
        );
        let recon = HashMap::new();
        let expected = HashSet::from([0, 1]);
        let parameter = obu(3, 0, &[7, 10, 10, 0x40]);
        let a = obu(6, 0, &[0xa0]);
        let b = obu(7, 0, &[0xb0]);
        let reserved = obu(24, 0, &[0x99]);
        let mut stream = parameter.clone();
        stream.extend(&a);
        stream.extend(&reserved);
        stream.extend(&b);
        let next = stream.len();
        stream.extend(&parameter);
        stream.extend(&b);
        stream.extend(&a);
        let (first, used) =
            parse_temporal_unit_with_substreams(&stream, &specs, &recon, &expected).unwrap();
        assert_eq!(used, next);
        assert_eq!(first.parameter_blocks.len(), 1);
        assert_eq!(
            first
                .audio_frames
                .iter()
                .map(|f| f.substream_id)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        let (second, used_second) =
            parse_temporal_unit_with_substreams(&stream[used..], &specs, &recon, &expected)
                .unwrap();
        assert_eq!(used + used_second, stream.len());
        assert_eq!(second.parameter_blocks.len(), 1);
        assert_eq!(
            second
                .audio_frames
                .iter()
                .map(|f| f.substream_id)
                .collect::<Vec<_>>(),
            [1, 0]
        );
    }

    #[test]
    fn reserved_before_delimiter_and_parameter_only_unit_are_preserved() {
        let kinds = HashMap::new();
        let recon = HashMap::new();
        let mut stream = obu(24, 0, &[3]);
        stream.extend(obu(4, 0, &[]));
        stream.extend(obu(3, 0, &[1, 1, 1, 0, 0, 0]));
        let next = stream.len();
        stream.extend(obu(4, 0, &[]));
        stream.extend(obu(6, 0, &[0xaa]));
        let (first, used) = parse_temporal_unit_with_kinds(&stream, &kinds, &recon).unwrap();
        assert_eq!(used, next);
        assert!(first.audio_frames.is_empty());
        assert_eq!(first.parameter_blocks.len(), 1);
        let (second, _) = parse_temporal_unit_with_kinds(&stream[used..], &kinds, &recon).unwrap();
        assert_eq!(second.audio_frames.len(), 1);
    }

    #[test]
    fn declared_membership_rejects_unknown_and_incomplete_frames() {
        let kinds = HashMap::new();
        let recon = HashMap::new();
        let expected = HashSet::from([0, 1]);
        let mut duplicate = obu(6, 0, &[1]);
        duplicate.extend(obu(6, 0, &[2]));
        assert!(
            parse_temporal_unit_with_substreams(&duplicate, &kinds, &recon, &expected).is_err()
        );
        assert!(
            parse_temporal_unit_with_substreams(&obu(8, 0, &[1]), &kinds, &recon, &expected)
                .is_err()
        );
        assert!(
            parse_temporal_unit_with_substreams(&obu(6, 0, &[1]), &kinds, &recon, &expected)
                .is_err()
        );
    }

    #[test]
    fn delimiter_free_audio_can_change_substream_order() {
        let kinds = HashMap::new();
        let recon = HashMap::new();
        let expected = HashSet::from([0, 1]);
        let mut stream = obu(6, 0, &[0xa0]);
        stream.extend(obu(7, 0, &[0xb0]));
        let boundary = stream.len();
        stream.extend(obu(5, 0, &[1, 0xb1]));
        stream.extend(obu(5, 0, &[0, 0xa1]));
        let (first, used) =
            parse_temporal_unit_with_substreams(&stream, &kinds, &recon, &expected).unwrap();
        assert_eq!(used, boundary);
        assert_eq!(first.audio_frames.len(), 2);
        let (second, consumed) =
            parse_temporal_unit_with_substreams(&stream[used..], &kinds, &recon, &expected)
                .unwrap();
        assert_eq!(used + consumed, stream.len());
        assert_eq!(second.audio_frames[0].substream_id, 1);
        assert_eq!(second.audio_frames[1].substream_id, 0);
        assert_eq!(second.audio_frames[0].payload, [0xb1]);
        assert_eq!(second.audio_frames[1].payload, [0xa1]);
    }

    #[test]
    fn mode_zero_parameter_block_inherits_descriptor_timing() {
        let mut specs = HashMap::new();
        specs.insert(
            9u32,
            ParameterBlockSpec {
                parameter_kind: ParameterDataKind::MixGain,
                param_definition_mode: false,
                duration: 960,
                constant_subblock_duration: 960,
                subblock_durations: Vec::new(),
            },
        );
        let recon = HashMap::new();
        // Mode 0 MixGain OBU: parameter_id=9, Step, -6.0 dB (0xFA00) — no duration/csd bytes!
        let mut stream = obu(3, 0, &[9, 0x00, 0xFA, 0x00]);
        stream.extend(obu(6, 0, &[0x11]));
        let (unit, used) = parse_temporal_unit_with_specs(&stream, &specs, &recon).unwrap();
        assert_eq!(used, stream.len());
        assert_eq!(unit.parameter_blocks.len(), 1);
        assert_eq!(unit.parameter_blocks[0].duration, 960);
        assert_eq!(unit.parameter_blocks[0].subblocks.len(), 1);
        assert_eq!(unit.parameter_blocks[0].subblocks[0].subblock_duration, 960);
        assert_eq!(unit.audio_frames.len(), 1);
    }
}

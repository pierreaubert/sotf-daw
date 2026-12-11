// ============================================================================
// IAMF Codec Wrappers
// ============================================================================
//
// IAMF substreams are encoded with standard codecs (Opus, AAC, FLAC, LPCM).
// This module handles substream reassembly and provides a trait for codec
// decoding that the engine layer implements using Symphonia.

use crate::error::{IamfError, IamfResult};
use crate::types::CodecId;

/// Trait for decoding an individual IAMF audio substream.
///
/// Implementations are provided by the engine layer using Symphonia or
/// other codec libraries.
pub trait SubstreamDecoder: Send {
    /// Decode a single audio frame payload into PCM samples.
    /// Returns interleaved f32 samples normalized to [-1.0, 1.0].
    fn decode_frame(&mut self, payload: &[u8]) -> IamfResult<Vec<f32>>;

    /// Get the number of output channels for this substream.
    fn channels(&self) -> usize;

    /// Reset the decoder state (e.g. after seeking).
    fn reset(&mut self);
}

/// LPCM passthrough decoder (no external codec needed)
pub struct LpcmDecoder {
    channels: usize,
    bit_depth: u16,
    little_endian: bool,
}

impl LpcmDecoder {
    /// Construct a decoder for big-endian signed integer samples.
    #[must_use]
    pub fn new(channels: usize, bit_depth: u16, _sample_rate: u32) -> Self {
        Self {
            channels,
            bit_depth,
            little_endian: false,
        }
    }
}

impl SubstreamDecoder for LpcmDecoder {
    fn decode_frame(&mut self, payload: &[u8]) -> IamfResult<Vec<f32>> {
        let width = match self.bit_depth {
            16 => 2,
            24 => 3,
            32 => 4,
            depth => {
                return Err(IamfError::CodecError(format!(
                    "Unsupported LPCM bit depth: {depth}"
                )));
            }
        };
        if self.channels == 0
            || !payload.len().is_multiple_of(width)
            || !(payload.len() / width).is_multiple_of(self.channels)
        {
            return Err(IamfError::CodecError(
                "Incomplete LPCM channel frame".into(),
            ));
        }

        let samples = payload.chunks_exact(width).map(|sample| {
            // Align the sign bit with bit 31 for all three integer widths.
            let mut bytes = [0; 4];
            let value = if self.little_endian {
                bytes[4 - width..].copy_from_slice(sample);
                i32::from_le_bytes(bytes)
            } else {
                bytes[..width].copy_from_slice(sample);
                i32::from_be_bytes(bytes)
            };
            value as f32 / 2_147_483_648.0
        });
        Ok(samples.collect())
    }

    fn channels(&self) -> usize {
        self.channels
    }

    fn reset(&mut self) {
        // Stateless
    }
}

pub mod symphonia;

pub use symphonia::{AacSubstreamDecoder, FlacSubstreamDecoder};

/// Factory function to create a decoder for a given codec.
///
/// LPCM is handled natively; AAC-LC and FLAC decode via Symphonia.
/// Opus substreams return an unsupported-codec error.
pub fn create_substream_decoder(
    codec_id: CodecId,
    channels: usize,
    bit_depth: u16,
    sample_rate: u32,
    decoder_config: &[u8],
) -> IamfResult<Box<dyn SubstreamDecoder>> {
    match codec_id {
        CodecId::Lpcm => {
            if !matches!(bit_depth, 16 | 24 | 32) {
                return Err(IamfError::CodecError(format!(
                    "Unsupported LPCM bit depth: {bit_depth}"
                )));
            }
            let mut decoder = LpcmDecoder::new(channels, bit_depth, sample_rate);
            decoder.little_endian = match decoder_config.first() {
                None | Some(0) => false,
                Some(1) => true,
                Some(flags) => {
                    return Err(IamfError::CodecError(format!(
                        "Unsupported LPCM sample format flags: {flags}"
                    )));
                }
            };
            Ok(Box::new(decoder))
        }
        CodecId::AacLc => Ok(Box::new(AacSubstreamDecoder::new(
            channels,
            sample_rate,
            decoder_config,
        )?)),
        CodecId::Flac => Ok(Box::new(FlacSubstreamDecoder::new(
            channels,
            sample_rate,
            decoder_config,
        )?)),
        CodecId::Opus => Err(IamfError::UnsupportedCodec(
            "Opus audio in IAMF files is unsupported".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lpcm_16bit_decode() {
        let mut decoder = LpcmDecoder::new(1, 16, 48000);

        // Silence (16-bit BE)
        let silence = [0u8; 4]; // 2 samples of silence
        let samples = decoder.decode_frame(&silence).unwrap();
        assert_eq!(samples.len(), 2);
        assert!(samples[0].abs() < 1e-6);
        assert!(samples[1].abs() < 1e-6);

        // Full-scale positive (big-endian)
        let full_pos = [0x7F, 0xFF]; // 32767 in BE
        let samples = decoder.decode_frame(&full_pos).unwrap();
        assert!((samples[0] - (32767.0 / 32768.0)).abs() < 1e-4);
    }

    #[test]
    fn test_lpcm_32bit_integer_decode() {
        let mut decoder = LpcmDecoder::new(1, 32, 48000);
        let bytes = 0x4000_0000_i32.to_be_bytes();
        let samples = decoder.decode_frame(&bytes).unwrap();
        assert_eq!(samples.len(), 1);
        assert!((samples[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn test_lpcm_24bit_decode() {
        let mut decoder = LpcmDecoder::new(1, 24, 48000);

        // Full-scale positive 24-bit big-endian: 0x7FFFFF = 8388607
        let full_pos = [0x7F, 0xFF, 0xFF];
        let samples = decoder.decode_frame(&full_pos).unwrap();
        assert_eq!(samples.len(), 1);
        assert!((samples[0] - (8_388_607.0 / 8_388_608.0)).abs() < 1e-4);

        // Full-scale negative 24-bit big-endian: 0x800000 = -8388608
        let full_neg = [0x80, 0x00, 0x00];
        let samples = decoder.decode_frame(&full_neg).unwrap();
        assert_eq!(samples.len(), 1);
        assert!((samples[0] - (-1.0)).abs() < 1e-4);
    }

    #[test]
    fn test_lpcm_channels() {
        let decoder = LpcmDecoder::new(6, 24, 48000);
        assert_eq!(decoder.channels(), 6);
    }

    #[test]
    fn test_lpcm_16bit_negative() {
        let mut decoder = LpcmDecoder::new(1, 16, 48000);

        // -1 in big-endian 16-bit: 0xFFFF
        let neg_one = [0xFF, 0xFF];
        let samples = decoder.decode_frame(&neg_one).unwrap();
        assert!((samples[0] - (-1.0 / 32768.0)).abs() < 1e-4);
    }

    #[test]
    fn test_lpcm_unsupported_bit_depth_errors() {
        let mut decoder = LpcmDecoder::new(1, 12, 48000);
        let result = decoder.decode_frame(&[0u8; 4]);
        assert!(result.is_err());
    }

    #[test]
    fn test_create_substream_decoder_lpcm() {
        let decoder = create_substream_decoder(CodecId::Lpcm, 2, 16, 48000, &[]);
        assert!(decoder.is_ok());
        assert_eq!(decoder.unwrap().channels(), 2);
    }

    #[test]
    fn test_create_substream_decoder_opus_errors() {
        let decoder = create_substream_decoder(CodecId::Opus, 2, 32, 48000, &[]);
        assert!(decoder.is_err());
    }

    #[test]
    fn test_create_substream_decoder_aac_needs_asc() {
        let decoder = create_substream_decoder(CodecId::AacLc, 2, 16, 48000, &[]);
        assert!(decoder.is_err());
    }

    #[test]
    fn test_create_substream_decoder_flac_needs_streaminfo() {
        let decoder = create_substream_decoder(CodecId::Flac, 1, 16, 48000, &[]);
        assert!(decoder.is_err());
    }

    #[test]
    fn test_lpcm_empty_payload() {
        let mut decoder = LpcmDecoder::new(1, 16, 48000);
        let samples = decoder.decode_frame(&[]).unwrap();
        assert_eq!(samples, [] as [f32; 0]);
    }

    #[test]
    fn test_lpcm_reset_is_noop() {
        let mut decoder = LpcmDecoder::new(1, 16, 48000);
        decoder.reset(); // should not panic
        let samples = decoder.decode_frame(&[0x7F, 0xFF]).unwrap();
        assert_eq!(samples.len(), 1);
    }

    #[test]
    fn test_lpcm_24bit_negative_sign_extend() {
        let mut decoder = LpcmDecoder::new(1, 24, 48000);

        // -1 as 24-bit big-endian: 0xFFFFFF
        let neg_one = [0xFF, 0xFF, 0xFF];
        let samples = decoder.decode_frame(&neg_one).unwrap();
        assert!((samples[0] - (-1.0 / 8_388_608.0)).abs() < 1e-4);
    }
}

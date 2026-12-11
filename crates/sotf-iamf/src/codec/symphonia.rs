// ============================================================================
// Symphonia-backed substream decoders (AAC-LC, FLAC)
// ============================================================================
//
// Pure-Rust IAMF substream decoding via Symphonia's AAC and FLAC decoders.
// IAMF audio frames carry raw codec packets (no ADTS/container framing);
// codec setup comes from the codec_config `decoder_config` bytes:
// AudioSpecificConfig for `mp4a`, the STREAMINFO metadata block for `fLaC`.

use super::SubstreamDecoder;
use crate::error::{IamfError, IamfResult};

use symphonia_bundle_flac::FlacDecoder as SymFlacDecoder;
use symphonia_codec_aac::AacDecoder as SymAacDecoder;
use symphonia_common::mpeg::audio::{AudioObjectType, AudioSpecificConfig};
use symphonia_core::audio::layouts::{CHANNEL_LAYOUT_MONO, CHANNEL_LAYOUT_STEREO};
use symphonia_core::audio::{Audio, AudioBuffer, GenericAudioBufferRef};
use symphonia_core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_FLAC};
use symphonia_core::codecs::audio::{
    AudioCodecId, AudioCodecParameters, AudioDecoder, AudioDecoderOptions,
};
use symphonia_core::packet::PacketRef;
use symphonia_core::units::{Duration, Timestamp};

/// Shared packet pump: wrap one raw IAMF frame payload as a Symphonia
/// packet, decode, and return planar-to-interleaved f32 samples in
/// [-1.0, 1.0].
fn decode_packet<D: AudioDecoder>(
    decoder: &mut D,
    payload: &[u8],
    what: &str,
) -> IamfResult<Vec<f32>> {
    let packet = PacketRef::new(0, Timestamp::default(), Duration::default(), payload);
    let decoded = decoder
        .decode_ref(&packet)
        .map_err(|e| IamfError::CodecError(format!("{what} decode failed: {e}")))?;

    let frames = decoded.frames();
    let nch = decoded.spec().channels().count();
    let mut out = vec![0.0f32; frames * nch];
    match decoded {
        GenericAudioBufferRef::F32(buf) => interleave(buf, &mut out, frames, nch, 1.0),
        // Symphonia's FLAC decoder left-justifies samples to 32 bits.
        GenericAudioBufferRef::S32(buf) => {
            interleave_i32(buf, &mut out, frames, nch, 1.0 / 2_147_483_648.0);
        }
        _ => {
            return Err(IamfError::CodecError(format!(
                "{what} produced an unexpected sample format"
            )));
        }
    }
    Ok(out)
}

fn interleave(buf: &AudioBuffer<f32>, out: &mut [f32], frames: usize, nch: usize, scale: f32) {
    for c in 0..nch {
        if let Some(plane) = buf.plane(c) {
            for (f, sample) in plane.iter().enumerate().take(frames) {
                out[f * nch + c] = *sample * scale;
            }
        }
    }
}

fn interleave_i32(buf: &AudioBuffer<i32>, out: &mut [f32], frames: usize, nch: usize, scale: f32) {
    for c in 0..nch {
        if let Some(plane) = buf.plane(c) {
            for (f, sample) in plane.iter().enumerate().take(frames) {
                out[f * nch + c] = (*sample as f32) * scale;
            }
        }
    }
}

fn base_params(
    codec: AudioCodecId,
    sample_rate: u32,
    decoder_config: &[u8],
) -> AudioCodecParameters {
    let mut params = AudioCodecParameters::new();
    params.for_codec(codec);
    params.with_sample_rate(sample_rate);
    if !decoder_config.is_empty() {
        params.with_extra_data(decoder_config.to_vec().into_boxed_slice());
    }
    params
}

/// AAC-LC substream decoder (IAMF `mp4a`).
///
/// `decoder_config` must carry the `AudioSpecificConfig`. Symphonia's AAC
/// decoder supports LC stereo/mono at 1024 samples per frame; anything
/// else is rejected at construction.
pub struct AacSubstreamDecoder {
    inner: SymAacDecoder,
    channels: usize,
}

pub(crate) fn aac_lc_config(bytes: &[u8]) -> IamfResult<AudioSpecificConfig> {
    let asc = AudioSpecificConfig::read(bytes)
        .map_err(|e| IamfError::CodecError(format!("Invalid AAC AudioSpecificConfig: {e}")))?;
    if asc.object_type != AudioObjectType::Lc || asc.samples != 1024 || asc.sbr_present {
        return Err(IamfError::UnsupportedCodec(
            "IAMF requires AAC-LC with 1024-sample frames".into(),
        ));
    }
    Ok(asc)
}

impl AacSubstreamDecoder {
    pub fn new(channels: usize, _sample_rate: u32, decoder_config: &[u8]) -> IamfResult<Self> {
        let asc = aac_lc_config(decoder_config)?;
        let layout = match channels {
            1 => CHANNEL_LAYOUT_MONO,
            2 => CHANNEL_LAYOUT_STEREO,
            _ => {
                return Err(IamfError::CodecError(format!(
                    "Invalid AAC substream width: {channels}"
                )));
            }
        };
        // IAMF signals stereo in the ASC even for an uncoupled substream.
        // Supply Symphonia the validated LC rate and the element's real width.
        let mut params = base_params(CODEC_ID_AAC, asc.sample_rate, &[]);
        params.with_channels(layout);
        let inner = SymAacDecoder::try_new(&params, &AudioDecoderOptions::default())
            .map_err(|e| IamfError::CodecError(format!("AAC setup failed: {e}")))?;
        Ok(Self { inner, channels })
    }
}

impl SubstreamDecoder for AacSubstreamDecoder {
    fn decode_frame(&mut self, payload: &[u8]) -> IamfResult<Vec<f32>> {
        decode_packet(&mut self.inner, payload, "AAC")
    }

    fn channels(&self) -> usize {
        self.channels
    }

    fn reset(&mut self) {
        self.inner.reset();
    }
}

/// FLAC substream decoder (IAMF `fLaC`).
///
/// `decoder_config` must carry the 34-byte STREAMINFO metadata block.
pub struct FlacSubstreamDecoder {
    inner: SymFlacDecoder,
    channels: usize,
}

impl FlacSubstreamDecoder {
    pub fn new(channels: usize, sample_rate: u32, decoder_config: &[u8]) -> IamfResult<Self> {
        if decoder_config.len() < 34 {
            return Err(IamfError::CodecError(format!(
                "FLAC substream needs a STREAMINFO decoder_config, got {} bytes",
                decoder_config.len()
            )));
        }
        if !(1..=8).contains(&channels) {
            return Err(IamfError::CodecError(format!(
                "Invalid FLAC substream width: {channels}"
            )));
        }
        // IAMF shares a single 2-channel STREAMINFO across all substreams even
        // when an individual substream is mono (e.g. C or LFE). Patch the 3-bit
        // (channels - 1) field at byte 12 bits [3:1] to the substream's actual
        // width so Symphonia decodes mono frames without interleaving plane 1.
        let mut patched_config = decoder_config.to_vec();
        patched_config[12] = (patched_config[12] & !0x0E) | (((channels - 1) as u8) << 1);
        let mut params = base_params(CODEC_ID_FLAC, sample_rate, &patched_config);
        match channels {
            1 => {
                params.with_channels(CHANNEL_LAYOUT_MONO);
            }
            2 => {
                params.with_channels(CHANNEL_LAYOUT_STEREO);
            }
            _ => {}
        }
        let inner = SymFlacDecoder::try_new(&params, &AudioDecoderOptions::default())
            .map_err(|e| IamfError::CodecError(format!("FLAC setup failed: {e}")))?;
        Ok(Self { inner, channels })
    }
}

impl SubstreamDecoder for FlacSubstreamDecoder {
    fn decode_frame(&mut self, payload: &[u8]) -> IamfResult<Vec<f32>> {
        decode_packet(&mut self.inner, payload, "FLAC")
    }

    fn channels(&self) -> usize {
        self.channels
    }

    fn reset(&mut self) {
        self.inner.reset();
    }
}

/// STREAMINFO for 48 kHz mono 16-bit, max block 32 (from `flac`
/// encoding a 440 Hz sine).
#[cfg(test)]
pub(crate) const TEST_STREAMINFO: &str =
    "0020002000001900001f0bb800f000005dc01964e7953bdf1b99cddc8a6487e0a0d0";
/// First raw FLAC frame (32 samples).
#[cfg(test)]
pub(crate) const TEST_FLAC_FRAME0: &str =
    "fff86a08001f7a16000000eb01d6007790d46bd1c47591c4d72ca6d6";
/// `AudioSpecificConfig`: AAC-LC, 48 kHz, stereo.
#[cfg(test)]
pub(crate) const TEST_ASC: &str = "1190";
/// First raw AAC frame (stereo priming frame, 1024 samples/channel).
#[cfg(test)]
pub(crate) const TEST_AAC_FRAME0: &str = "de02004c61766336302e33312e3130320042501fffffe00a4b4a3b4c41d13eb278d4f5f56d54b91722392249f1700c2bb9d2d5059eb28c5bf01bb6157e7a28c7845a1b4b037c18181819103031b060606448911b366c181912206366cd9b448914b29b8a28a28a28a2a41be9bc3a27d64f1a9ebeadaa9722e44724491700000000000070";

#[cfg(test)]
mod tests {
    use super::*;

    fn h(hex: &str) -> Vec<u8> {
        assert!(hex.len().is_multiple_of(2));
        hex.as_bytes()
            .chunks(2)
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn iamf_mono_aac_uses_element_channel_count() {
        // IAMF requires a stereo ASC, even for an uncoupled mono substream.
        let mut decoder = AacSubstreamDecoder::new(1, 44_100, &h("1210")).unwrap();
        // FFmpeg 9.1, 44.1 kHz mono AAC-LC silence, without its ADTS header.
        let pcm = decoder.decode_frame(&h("00002007")).unwrap();
        assert_eq!(pcm.len(), 1024);
        assert!(pcm.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn flac_decodes_first_frame_bit_exact() {
        let mut dec = FlacSubstreamDecoder::new(1, 48000, &h(TEST_STREAMINFO)).expect("FLAC setup");
        assert_eq!(dec.channels(), 1);
        let pcm = dec.decode_frame(&h(TEST_FLAC_FRAME0)).expect("decode");
        // Lossless 32-sample sine start, verified against ffmpeg decode.
        let expected = [
            0.0f32,
            0.007_171_631,
            0.014_343_262,
            0.021_484_375,
            0.028_533_936,
            0.035_461_426,
            0.042_327_88,
            0.049_011_23,
            0.055_541_992,
            0.061_920_166,
            0.068_054_2,
            0.073_974_61,
            0.079_650_88,
            0.085_052_49,
            0.090_209_96,
            0.095_031_74,
            0.099_517_82,
            0.103_729_25,
            0.107_574_46,
            0.111_053_47,
            0.114_166_26,
            0.116_882_324,
            0.119_262_695,
            0.121_215_82,
            0.122_741_7,
            0.123_901_37,
            0.124_633_79,
            0.124_969_48,
            0.124_877_93,
            0.124_359_13,
            0.123_443_6,
            0.122_100_83,
        ];
        assert_eq!(pcm.len(), expected.len());
        for (got, want) in pcm.iter().zip(expected.iter()) {
            assert!((got - want).abs() < 1e-9, "got {got}, want {want}");
        }
    }

    #[test]
    fn flac_rejects_short_streaminfo() {
        match FlacSubstreamDecoder::new(1, 48000, &[0u8; 10]) {
            Err(IamfError::CodecError(_)) => {}
            _ => panic!("short STREAMINFO must be a CodecError"),
        }
    }

    #[test]
    fn flac_rejects_garbage_frame() {
        let mut dec = FlacSubstreamDecoder::new(1, 48000, &h(TEST_STREAMINFO)).expect("FLAC setup");
        let err = dec.decode_frame(&[0u8; 28]).unwrap_err();
        assert!(matches!(err, IamfError::CodecError(_)));
    }

    /// Three consecutive raw AAC frames (stereo 440 Hz sine, 64 kbit/s):
    /// priming frame, onset, then steady sine.
    const AAC_FRAMES: [&str; 3] = [
        "de02004c61766336302e33312e3130320042501fffffe00a4b4a3b4c41d13eb278d4f5f56d54b91722392249f1700c2bb9d2d5059eb28c5bf01bb6157e7a28c7845a1b4b037c18181819103031b060606448911b366c181912206366cd9b448914b29b8a28a28a28a2a41be9bc3a27d64f1a9ebeadaa9722e44724491700000000000070",
        "214a6cfe1f87e1f84c592bb2c97564bab29d37fbf9d5b6f5739ffe3f7f3ad71abd7edffc7efe75ae357af7ffe9f8f3ad6b5ab1b53b36eb9e798091b4a4f4b5ace54cfcee7fd092d6d4060dd03e942be940fa7d35980fa7d3e9401f4fa7d3581f4fa7d35d06007d3e9f4d666c00451a021b7a64120a279dd75a6239aac4421899f2899f2899f2f9444c1f2f9718983e5f2e24c1f2f97ca288801f2f97cb8c51000950e584fc079c59c0909090909090909090909090939303b60ef83be0ef8dfefe756dad5ce7ff8fdfceb415ffc7efe75a0e3ffa7e3ceb400000000000000038",
        "2178cffffff0009667127502427dbfbff3c5ebae27522e5cd48e2b92d57ed4036a719a0b7163cf1f0c719a666427ae491dc0d99a666477dfde13fc7c363dfde11f1f1987bfbc27c9f0da5d44d9fc3b268c04c913c1d4abaf3b2586faaf113edfdff9e2f5d713a9172e6a4715c96ab400000000000070",
    ];

    fn rms(v: &[f32]) -> f32 {
        (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt()
    }

    #[test]
    fn aac_decodes_three_frames() {
        let mut dec = AacSubstreamDecoder::new(2, 48000, &h(TEST_ASC)).expect("AAC setup");
        assert_eq!(dec.channels(), 2);
        let frames: Vec<Vec<f32>> = AAC_FRAMES
            .iter()
            .map(|f| dec.decode_frame(&h(f)).expect("decode"))
            .collect();
        for pcm in &frames {
            // Stereo, 1024 samples per channel.
            assert_eq!(pcm.len(), 2048);
        }
        // Frame 0 is encoder priming (near silence); frames 1-2 carry the
        // sine onset. Levels verified against ffmpeg's AAC decoder.
        assert!(rms(&frames[0]) < 0.01);
        assert!((rms(&frames[1]) - 0.062_461_52).abs() < 1e-6);
        assert!((rms(&frames[2]) - 0.058_768_31).abs() < 1e-6);
        // Deterministic decoder output: exact onset samples.
        let want = [0.004_091_443_f32, 0.004_063_033, 0.007_198_739, 0.007_190_457];
        for (got, w) in frames[1][..4].iter().zip(want.iter()) {
            assert!((got - w).abs() < 1e-6, "got {got}, want {w}");
        }
    }

    #[test]
    fn aac_rejects_missing_asc() {
        match AacSubstreamDecoder::new(2, 48000, &[]) {
            Err(IamfError::CodecError(_)) => {}
            _ => panic!("missing ASC must be a CodecError"),
        }
    }

    #[test]
    fn aac_rejects_garbage_frame() {
        let mut dec = AacSubstreamDecoder::new(2, 48000, &h(TEST_ASC)).expect("AAC setup");
        let err = dec.decode_frame(&[0u8; 132]).unwrap_err();
        assert!(matches!(err, IamfError::CodecError(_)));
    }
}

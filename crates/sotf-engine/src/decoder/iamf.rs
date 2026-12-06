// ============================================================================
// IAMF Audio Decoder - Engine Integration
// ============================================================================
//
// Adapter between sotf_iamf::IamfDecoder and the engine's AudioDecoder trait.
// The IAMF decoder handles demuxing, codec decoding, and spatial rendering
// internally; this wrapper just provides the AudioDecoder interface.

use crate::decoder::core::{AudioDecoder, AudioSpec, DecodedAudio};
use crate::decoder::error::{AudioDecoderError, AudioDecoderResult};
use crate::decoder::formats::AudioFormat;

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

/// IAMF audio decoder wrapping the pure Rust sotf-iamf crate.
pub struct IamfAudioDecoder {
    decoder: sotf_iamf::IamfDecoder,
    spec: AudioSpec,
    eof: bool,
}

impl IamfAudioDecoder {
    pub fn new<P: AsRef<Path>>(path: P) -> AudioDecoderResult<Self> {
        let file = File::open(path.as_ref()).map_err(|e| {
            AudioDecoderError::FileNotFound(format!("{}: {}", path.as_ref().display(), e))
        })?;
        let reader = BufReader::new(file);

        let decoder = sotf_iamf::IamfDecoder::open(reader).map_err(|e| match e {
            sotf_iamf::error::IamfError::UnsupportedCodec(reason) => {
                AudioDecoderError::UnsupportedCodec(reason)
            }
            _ => AudioDecoderError::InvalidFile(format!("IAMF open failed: {e}")),
        })?;

        let iamf_spec = decoder.spec();

        let spec = AudioSpec {
            sample_rate: iamf_spec.sample_rate,
            channels: iamf_spec.output_channels,
            bits_per_sample: iamf_spec.bit_depth.max(16),
            total_frames: None, // IAMF doesn't expose total frame count upfront
        };

        log::info!(
            "IAMF decoder: {}Hz, {}ch, {}-bit, {} samples/frame",
            spec.sample_rate,
            spec.channels,
            spec.bits_per_sample,
            iamf_spec.num_samples_per_frame,
        );

        Ok(Self {
            decoder,
            spec,
            eof: false,
        })
    }

    fn prepare_decode_dest(dest: &mut DecodedAudio, spec: &AudioSpec, frame_position: u64) {
        dest.samples.clear();
        dest.spec = spec.clone();
        dest.frame_position = frame_position;
    }
}

impl AudioDecoder for IamfAudioDecoder {
    fn spec(&self) -> &AudioSpec {
        &self.spec
    }

    fn format(&self) -> AudioFormat {
        AudioFormat::Iamf
    }

    fn decode_into(&mut self, dest: &mut DecodedAudio) -> AudioDecoderResult<usize> {
        let frame_position = self.decoder.position();
        Self::prepare_decode_dest(dest, &self.spec, frame_position);

        if self.eof {
            return Ok(0);
        }

        loop {
            match self.decoder.decode_next_into(&mut dest.samples) {
                Ok(0) if !self.decoder.is_eof() => continue,
                Ok(0) | Err(sotf_iamf::error::IamfError::EndOfStream) => {
                    self.eof = true;
                    return Ok(0);
                }
                Ok(frames) => {
                    dest.frame_position = self.decoder.position().saturating_sub(frames as u64);
                    return Ok(frames);
                }
                Err(e) => {
                    return Err(AudioDecoderError::DecodingFailed(format!(
                        "IAMF decode error: {e}"
                    )));
                }
            }
        }
    }

    fn seek(&mut self, frame_position: u64) -> AudioDecoderResult<()> {
        self.decoder
            .seek(frame_position)
            .map_err(|e| AudioDecoderError::SeekFailed(format!("IAMF seek error: {e}")))?;
        self.eof = false;
        Ok(())
    }

    fn position(&self) -> u64 {
        self.decoder.position()
    }

    fn is_eof(&self) -> bool {
        self.eof
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../sotf-iamf/tests/data")
            .join(name)
    }

    #[test]
    fn opus_fixture_reports_actionable_unsupported_codec() {
        let error = match IamfAudioDecoder::new(fixture("noise_3s_stereo_opus.iamf")) {
            Ok(_) => panic!("Opus fixture unexpectedly supported"),
            Err(error) => error,
        };
        let message = crate::decoder::error::user_friendly_error(&error);
        assert!(matches!(error, AudioDecoderError::UnsupportedCodec(_)));
        assert!(
            message.contains("Opus") && message.contains("Convert"),
            "{message}"
        );
    }

    #[test]
    fn variable_size_pcm_fixture_decodes_all_frames() {
        let mut decoder = IamfAudioDecoder::new(fixture("tones_256samp_5p1_pcm.iamf"))
            .expect("open variable-size IAMF");
        let mut output = DecodedAudio {
            spec: decoder.spec().clone(),
            samples: Vec::new(),
            frame_position: 0,
        };
        let mut frames = 0;
        let mut nonzero = false;
        loop {
            let count = decoder.decode_into(&mut output).expect("decode IAMF");
            assert_eq!(
                output.samples.len(),
                count * decoder.spec().channels as usize
            );
            nonzero |= output.samples.iter().any(|sample| sample.abs() > 1e-6);
            assert!(output.samples.iter().all(|sample| sample.is_finite()));
            frames += count;
            if count == 0 {
                break;
            }
        }
        assert_eq!(frames, 256);
        assert!(nonzero);
        assert!(decoder.is_eof());
    }

    #[test]
    fn prepare_decode_dest_overwrites_reused_buffer() {
        let spec = AudioSpec {
            sample_rate: 48_000,
            channels: 6,
            bits_per_sample: 32,
            total_frames: None,
        };
        let mut dest = DecodedAudio {
            spec: AudioSpec {
                sample_rate: 44_100,
                channels: 2,
                bits_per_sample: 16,
                total_frames: Some(10),
            },
            samples: vec![1.0, 2.0, 3.0],
            frame_position: 12,
        };

        IamfAudioDecoder::prepare_decode_dest(&mut dest, &spec, 256);

        assert!(dest.samples.is_empty());
        assert_eq!(dest.spec, spec);
        assert_eq!(dest.frame_position, 256);
    }
}

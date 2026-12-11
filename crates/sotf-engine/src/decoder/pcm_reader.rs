// ============================================================================
// PcmDecoder — Pass-through decoder for pre-decoded PCM streams
// ============================================================================
//
// Used when a streaming service (e.g. Spotify via librespot) provides raw PCM
// samples instead of an encoded audio file. The decoder simply reads f32
// samples from the provided reader without any Symphonia decoding.

use crate::decoder::core::{AudioDecoder, AudioSpec, DecodedAudio};
use crate::decoder::error::{AudioDecoderError, AudioDecoderResult};
use crate::decoder::formats::AudioFormat;
use std::io::Read;

/// Decoder for raw interleaved f32 PCM streams.
///
/// The reader must produce f32 little-endian samples (4 bytes per sample).
/// Channels are interleaved: L0 R0 L1 R1 ...
pub struct PcmDecoder {
    spec: AudioSpec,
    reader: Box<dyn Read + Send>,
    position: u64,
    eof: bool,
    /// Aligned temporary sample buffer for reading from the stream.
    read_buf: Vec<f32>,
    pending_bytes: usize,
}

impl PcmDecoder {
    /// Create a new PCM decoder.
    ///
    /// - `sample_rate`: e.g. 44100
    /// - `channels`: e.g. 2
    /// - `bits_per_sample`: for metadata only (always reads f32)
    /// - `total_frames`: None for live/infinite streams
    /// - `reader`: produces interleaved f32 little-endian bytes
    #[must_use]
    pub fn new(
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        total_frames: Option<u64>,
        reader: Box<dyn Read + Send>,
    ) -> Self {
        let spec = AudioSpec {
            sample_rate,
            channels,
            bits_per_sample,
            total_frames,
        };

        // Pre-allocate one chunk of aligned f32 storage. The reader writes
        // directly into its byte view, then we bulk-copy decoded samples.
        let chunk_samples = 1024 * channels as usize;
        Self {
            spec,
            reader,
            position: 0,
            eof: false,
            read_buf: vec![0.0; chunk_samples],
            pending_bytes: 0,
        }
    }
}

impl AudioDecoder for PcmDecoder {
    fn spec(&self) -> &AudioSpec {
        &self.spec
    }

    fn format(&self) -> AudioFormat {
        AudioFormat::Wav // Closest match for raw PCM
    }

    fn decode_into(&mut self, dest: &mut DecodedAudio) -> AudioDecoderResult<usize> {
        dest.samples.clear();
        dest.frame_position = self.position;
        dest.spec = self.spec.clone();

        if self.eof {
            return Ok(0);
        }
        if self.spec.channels == 0 || self.spec.sample_rate == 0 {
            self.eof = true;
            return Err(AudioDecoderError::ConfigError(
                "PCM requires a positive sample rate and channel count".into(),
            ));
        }

        // Read a chunk of raw bytes
        let read_bytes = bytemuck::cast_slice_mut::<f32, u8>(&mut self.read_buf);
        let bytes_to_read = read_bytes.len();
        let mut total_read = self.pending_bytes;

        while total_read < bytes_to_read {
            match self.reader.read(&mut read_bytes[total_read..]) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    total_read += n;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    self.pending_bytes = total_read;
                    break;
                }
                Err(e) => {
                    self.eof = true;
                    return Err(AudioDecoderError::IoError(e.to_string()));
                }
            }
        }

        if total_read == 0 {
            return if self.eof {
                Ok(0)
            } else {
                Err(AudioDecoderError::BufferUnderrun)
            };
        }

        let frame_bytes = usize::from(self.spec.channels) * size_of::<f32>();
        if self.eof && !total_read.is_multiple_of(frame_bytes) {
            return Err(AudioDecoderError::DecodingFailed(format!(
                "Service PCM ended with {} of {frame_bytes} bytes in its last frame",
                total_read % frame_bytes
            )));
        }
        let complete_bytes = total_read - total_read % frame_bytes;
        if complete_bytes == 0 {
            return Err(AudioDecoderError::BufferUnderrun);
        }
        let num_samples = complete_bytes / size_of::<f32>();

        #[cfg(target_endian = "big")]
        {
            for sample in &mut self.read_buf[..num_samples] {
                let bits = u32::from_le_bytes(sample.to_ne_bytes());
                *sample = f32::from_bits(bits);
            }
        }
        let samples = &self.read_buf[..num_samples];
        if let Some(index) = samples.iter().position(|sample| !sample.is_finite()) {
            self.eof = true;
            let frame = self
                .position
                .saturating_add((index / usize::from(self.spec.channels)) as u64);
            return Err(AudioDecoderError::DecodingFailed(format!(
                "Non-finite service PCM sample at frame {frame}"
            )));
        }
        dest.samples.extend_from_slice(samples);
        let remaining = total_read - complete_bytes;
        bytemuck::cast_slice_mut::<f32, u8>(&mut self.read_buf)
            .copy_within(complete_bytes..total_read, 0);
        self.pending_bytes = remaining;

        let frames = num_samples / self.spec.channels as usize;
        self.position = self.position.saturating_add(frames as u64);

        Ok(frames)
    }

    fn seek(&mut self, _frame_position: u64) -> AudioDecoderResult<()> {
        Err(AudioDecoderError::SeekFailed(
            "Seeking not supported for service PCM streams".to_string(),
        ))
    }

    fn position(&self) -> u64 {
        self.position
    }

    fn is_eof(&self) -> bool {
        self.eof
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn invalid_pcm_geometry_cannot_stall_the_reader() {
        for (rate, channels) in [(0, 2), (48_000, 0)] {
            let mut decoder = PcmDecoder::new(rate, channels, 32, None, Box::new(std::io::empty()));
            let mut dest = DecodedAudio::new(decoder.spec().clone());
            assert!(matches!(
                decoder.decode_into(&mut dest),
                Err(AudioDecoderError::ConfigError(_))
            ));
            assert!(decoder.is_eof());
            assert_eq!(dest.frame_count(), 0);
        }
    }

    #[test]
    fn test_pcm_decoder_reads_f32_samples() {
        // Create a buffer with 4 stereo frames of f32 data
        let samples: Vec<f32> = vec![
            0.5, -0.5, // frame 0: L, R
            0.25, -0.25, // frame 1
            0.75, -0.75, // frame 2
            1.0, -1.0, // frame 3
        ];
        let mut bytes = Vec::new();
        for s in &samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }

        let reader = Box::new(Cursor::new(bytes));
        let mut decoder = PcmDecoder::new(44100, 2, 16, Some(4), reader);

        assert_eq!(decoder.spec().sample_rate, 44100);
        assert_eq!(decoder.spec().channels, 2);
        assert!(!decoder.is_eof());

        let mut dest = DecodedAudio::new(decoder.spec().clone());
        let frames = decoder.decode_into(&mut dest).unwrap();

        assert_eq!(frames, 4);
        assert_eq!(dest.samples.len(), 8);
        assert!((dest.samples[0] - 0.5).abs() < 1e-6);
        assert!((dest.samples[1] - (-0.5)).abs() < 1e-6);
        assert_eq!(decoder.position(), 4);
    }

    #[test]
    fn test_pcm_decoder_reuses_destination_capacity() {
        let samples = vec![0.25f32; 4096];
        let mut bytes = Vec::new();
        for s in &samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }

        let reader = Box::new(Cursor::new(bytes));
        let mut decoder = PcmDecoder::new(48000, 2, 32, Some(2048), reader);
        let mut dest = DecodedAudio::new(decoder.spec().clone());

        let frames = decoder.decode_into(&mut dest).unwrap();
        assert_eq!(frames, 1024);
        let ptr = dest.samples.as_ptr();
        let capacity = dest.samples.capacity();

        let frames = decoder.decode_into(&mut dest).unwrap();
        assert_eq!(frames, 1024);
        assert_eq!(dest.samples.as_ptr(), ptr);
        assert_eq!(dest.samples.capacity(), capacity);
    }

    #[test]
    fn test_pcm_decoder_eof() {
        let reader = Box::new(Cursor::new(Vec::<u8>::new()));
        let mut decoder = PcmDecoder::new(44100, 2, 16, None, reader);

        let mut dest = DecodedAudio::new(AudioSpec {
            sample_rate: 1,
            channels: 1,
            bits_per_sample: 8,
            total_frames: Some(1),
        });
        dest.samples.extend_from_slice(&[0.25, -0.25]);
        dest.frame_position = 99;

        let frames = decoder.decode_into(&mut dest).unwrap();

        assert_eq!(frames, 0);
        assert!(decoder.is_eof());
        assert!(dest.samples.is_empty());
        assert_eq!(dest.spec, *decoder.spec());
        assert_eq!(dest.frame_position, decoder.position());
    }

    #[test]
    fn retryable_reads_preserve_partial_samples_and_frames() {
        use std::collections::VecDeque;
        struct Fragmented(VecDeque<Option<Vec<u8>>>);
        impl Read for Fragmented {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                match self.0.pop_front() {
                    Some(Some(bytes)) => {
                        out[..bytes.len()].copy_from_slice(&bytes);
                        Ok(bytes.len())
                    }
                    Some(None) => Err(std::io::ErrorKind::WouldBlock.into()),
                    None => Ok(0),
                }
            }
        }
        let samples = [0.25f32, -0.5, 0.75, -1.0];
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let reader = Fragmented(VecDeque::from([
            Some(bytes[..3].to_vec()),
            None,
            Some(bytes[3..10].to_vec()),
            None,
            Some(bytes[10..].to_vec()),
        ]));
        let mut decoder = PcmDecoder::new(48_000, 2, 32, None, Box::new(reader));
        let mut dest = DecodedAudio::new(decoder.spec().clone());
        assert!(matches!(
            decoder.decode_into(&mut dest),
            Err(AudioDecoderError::BufferUnderrun)
        ));
        assert_eq!(decoder.position(), 0);
        assert_eq!(decoder.decode_into(&mut dest).unwrap(), 1);
        assert_eq!(dest.samples, samples[..2]);
        assert_eq!(decoder.decode_into(&mut dest).unwrap(), 1);
        assert_eq!(dest.samples, samples[2..]);
        assert_eq!(decoder.decode_into(&mut dest).unwrap(), 0);
        assert!(decoder.is_eof());
    }

    #[test]
    fn test_pcm_decoder_seek_unsupported() {
        let reader = Box::new(Cursor::new(Vec::<u8>::new()));
        let mut decoder = PcmDecoder::new(44100, 2, 16, None, reader);

        assert!(decoder.seek(100).is_err());
    }
}

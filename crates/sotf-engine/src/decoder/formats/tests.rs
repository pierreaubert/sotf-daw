use super::audio_format::AudioFormat;
use super::dsd_decode_capability::DsdDecodeCapability;
use super::symphonia_decoder::SymphoniaDecoder;
use crate::decoder::core::{AudioDecoder, AudioSpec, DecodedAudio};
use symphonia::core::codecs::audio::well_known;

#[cfg(test)]
mod tests_decoder {
    use super::super::*;
    use super::*;
    use hound::{SampleFormat, WavSpec, WavWriter};
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn create_test_wav() -> NamedTempFile {
        let spec = WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let temp_file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        let mut writer = WavWriter::create(temp_file.path(), spec).unwrap();

        for frame in 0..512 {
            let sample = if frame % 2 == 0 {
                i16::MAX / 4
            } else {
                -i16::MAX / 4
            };
            writer.write_sample(sample).unwrap();
            writer.write_sample(-sample).unwrap();
        }

        writer.finalize().unwrap();
        temp_file
    }

    struct ClockReader {
        inner: Box<dyn symphonia::core::formats::FormatReader>,
        first: bool,
        fail_seek: bool,
        sought: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
    }

    impl symphonia::core::formats::FormatReader for ClockReader {
        fn format_info(&self) -> &symphonia::core::formats::FormatInfo {
            self.inner.format_info()
        }
        fn media_info(&self) -> &symphonia::core::formats::MediaInfo {
            self.inner.media_info()
        }
        fn metadata(&mut self) -> symphonia::core::meta::Metadata<'_> {
            self.inner.metadata()
        }
        fn tracks(&self) -> &[symphonia::core::formats::Track] {
            self.inner.tracks()
        }
        fn seek(
            &mut self,
            _: symphonia::core::formats::SeekMode,
            to: symphonia::core::formats::SeekTo,
        ) -> symphonia::core::errors::Result<symphonia::core::formats::SeekedTo> {
            use symphonia::core::formats::{SeekTo, SeekedTo};
            use symphonia::core::units::Timestamp;
            let SeekTo::Timestamp { ts, track_id } = to else {
                panic!("expected timestamp")
            };
            *self.sought.lock().unwrap() = Some(ts.get());
            if self.fail_seek {
                return Err(symphonia::core::errors::Error::Unsupported("seek"));
            }
            Ok(SeekedTo {
                track_id,
                required_ts: ts,
                actual_ts: Timestamp::new(ts.get() - 2),
            })
        }
        fn next_packet(
            &mut self,
        ) -> symphonia::core::errors::Result<Option<symphonia::core::packet::Packet>> {
            use symphonia::core::packet::Packet;
            use symphonia::core::units::{Duration, Timestamp};
            if self.first {
                self.first = false;
                return Ok(Some(Packet::new(
                    0,
                    Timestamp::new(100),
                    Duration::new(10),
                    vec![0],
                )));
            }
            self.inner.next_packet()
        }
        fn into_inner<'s>(self: Box<Self>) -> symphonia::core::io::MediaSourceStream<'s>
        where
            Self: 's,
        {
            self.inner.into_inner()
        }
    }

    struct CorruptFirst {
        inner: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
        first: bool,
        resets: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl symphonia::core::codecs::audio::AudioDecoder for CorruptFirst {
        fn reset(&mut self) {
            self.resets
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.reset();
        }
        fn codec_info(&self) -> &symphonia::core::codecs::CodecInfo {
            self.inner.codec_info()
        }
        fn codec_params(&self) -> &symphonia::core::codecs::audio::AudioCodecParameters {
            self.inner.codec_params()
        }
        fn decode_ref(
            &mut self,
            packet: &symphonia::core::packet::PacketRef<'_>,
        ) -> symphonia::core::errors::Result<symphonia::core::audio::GenericAudioBufferRef<'_>>
        {
            if self.first {
                self.first = false;
                return Err(symphonia::core::errors::Error::DecodeError("corrupt"));
            }
            self.inner.decode_ref(packet)
        }
        fn finalize(&mut self) -> symphonia::core::codecs::audio::FinalizeResult {
            self.inner.finalize()
        }
        fn last_decoded(&self) -> symphonia::core::audio::GenericAudioBufferRef<'_> {
            self.inner.last_decoded()
        }
    }

    #[test]
    fn non_sample_timebase_tracks_skips_and_seeks() {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };
        use symphonia::core::units::{TimeBase, Timestamp};
        let wav = create_test_wav();
        let mut decoder = SymphoniaDecoder::new(wav.path()).unwrap();
        let sought = Arc::new(Mutex::new(None));
        decoder.format_reader = Box::new(ClockReader {
            inner: decoder.format_reader,
            first: true,
            fail_seek: false,
            sought: sought.clone(),
        });
        let resets = Arc::new(AtomicUsize::new(0));
        decoder.decoder = Box::new(CorruptFirst {
            inner: decoder.decoder,
            first: true,
            resets: resets.clone(),
        });
        decoder.time_base = TimeBase::try_new(1, 1_000);
        decoder.start_ts = Timestamp::new(100);

        let audio = decoder.decode_next().unwrap().unwrap();
        assert_eq!(audio.frame_position, 480);
        assert_eq!(decoder.position(), 480 + audio.frame_count() as u64);
        decoder.seek(4_800).unwrap();
        assert_eq!(*sought.lock().unwrap(), Some(200));
        assert_eq!(decoder.position(), 4_704);
        assert_eq!(resets.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn failed_seek_preserves_pending_stream_audio() {
        use std::sync::{Arc, Mutex};
        let wav = create_test_wav();
        let mut decoder = SymphoniaDecoder::new(wav.path()).unwrap();
        decoder.format_reader = Box::new(ClockReader {
            inner: decoder.format_reader,
            first: false,
            fail_seek: true,
            sought: Arc::new(Mutex::new(None)),
        });
        let mut pending = DecodedAudio::new(decoder.spec.clone());
        pending.samples = vec![0.5, -0.5];
        decoder.pending_decoded = Some(pending);
        assert!(decoder.seek(0).is_err());
        assert_eq!(decoder.decode_next().unwrap().unwrap().samples, [0.5, -0.5]);
    }

    #[test]
    fn test_symphonia_decoder_creation_fails_for_nonexistent() {
        let result = SymphoniaDecoder::new("nonexistent.flac");
        assert!(result.is_err());
    }

    #[test]
    fn test_symphonia_decoder_format_detection() {
        // Test that the decoder can detect supported formats from extensions
        // This would require actual audio files for proper testing
        assert_eq!(AudioFormat::Flac.as_str(), "FLAC");
        assert_eq!(AudioFormat::Mp3.as_str(), "MP3");
        assert_eq!(AudioFormat::Aac.as_str(), "AAC");
        assert_eq!(AudioFormat::Alac.as_str(), "ALAC");
        assert_eq!(AudioFormat::Wav.as_str(), "WAV");
        assert_eq!(AudioFormat::Vorbis.as_str(), "Vorbis");
        assert_eq!(AudioFormat::Aiff.as_str(), "AIFF");
    }

    #[test]
    fn test_mp3_decoding_with_large_id3_tags() {
        let mp3 = include_bytes!("../../../tests/data/mp3/tone-1khz-stereo-44100.mp3");
        let mut reference = None;
        for version in [None, Some(3), Some(4)] {
            let mut file = tempfile::Builder::new().suffix(".mp3").tempfile().unwrap();
            if let Some(version) = version {
                // Embedded artwork can exceed the probe's 1 MiB scan limit.
                // Valid ID3 padding exercises tag skipping without a large fixture.
                let tag_size = 2 * 1024 * 1024;
                let mut header = [b'I', b'D', b'3', version, 0, 0, 0, 0, 0, 0];
                for (index, shift) in [21, 14, 7, 0].into_iter().enumerate() {
                    header[6 + index] = ((tag_size >> shift) & 0x7f) as u8;
                }
                file.write_all(&header).unwrap();
                file.write_all(&vec![0; tag_size]).unwrap();
            }
            file.write_all(mp3).unwrap();
            file.flush().unwrap();

            let mut decoder = SymphoniaDecoder::new(file.path())
                .unwrap_or_else(|error| panic!("MP3 with ID3 version {version:?}: {error}"));
            assert_eq!(decoder.format(), AudioFormat::Mp3);
            assert_eq!(decoder.spec().sample_rate, 44_100);
            assert_eq!(decoder.spec().channels, 2);
            let mut samples = Vec::new();
            // The quarter-second fixture has fewer than 64 MPEG audio packets.
            for _ in 0..64 {
                match decoder.decode_next().unwrap() {
                    Some(audio) => samples.extend(audio.samples),
                    None => break,
                }
            }
            assert!(decoder.is_eof(), "MP3 decoding must reach EOF");
            assert!(
                samples.len() >= 22_050,
                "Expected a quarter second of stereo PCM"
            );
            assert!(samples.iter().all(|sample| sample.is_finite()));
            let rms = (samples
                .iter()
                .map(|sample| f64::from(*sample).powi(2))
                .sum::<f64>()
                / samples.len() as f64)
                .sqrt();
            assert!(
                rms > 0.01 && rms < 0.2,
                "Expected audible, unclipped tone PCM: {rms}"
            );
            if let Some(reference) = &reference {
                assert_eq!(
                    &samples, reference,
                    "ID3 metadata must not change decoded audio"
                );
            } else {
                reference = Some(samples);
            }
        }
    }

    #[test]
    fn test_alac_codec_maps_to_lossless_alac_format() {
        let format = SymphoniaDecoder::format_from_codec(well_known::CODEC_ID_ALAC);
        assert_eq!(format, AudioFormat::Alac);
        assert!(format.is_lossless());
    }

    #[test]
    fn unrecognized_probed_codec_is_not_reported_as_mp3() {
        let format = SymphoniaDecoder::format_from_codec(well_known::CODEC_ID_PCM_S16BE);
        assert_eq!(format, AudioFormat::Unknown);
        assert_eq!(format.as_str(), "Unknown");
    }

    #[test]
    fn extensionless_big_endian_pcm_decodes_without_mp3_label() {
        use std::io::Cursor;
        use symphonia::core::formats::probe::Hint;

        let mut aiff = Vec::new();
        aiff.extend_from_slice(b"FORM\0\0\0\x32AIFFCOMM\0\0\0\x12");
        aiff.extend_from_slice(&[0, 1, 0, 0, 0, 2, 0, 16]);
        aiff.extend_from_slice(&[0x40, 0x0e, 0xbb, 0x80, 0, 0, 0, 0, 0, 0]);
        aiff.extend_from_slice(b"SSND\0\0\0\x0c\0\0\0\0\0\0\0\0");
        aiff.extend_from_slice(&[0x40, 0x00, 0xc0, 0x00]);
        let mut decoder =
            SymphoniaDecoder::from_media_source(Box::new(Cursor::new(aiff)), Hint::new(), "stream")
                .unwrap();
        assert_eq!(decoder.format(), AudioFormat::Unknown);
        let audio = decoder.decode_next().unwrap().unwrap();
        assert_eq!(audio.samples, [0.5, -0.5]);
    }

    #[test]
    fn test_symphonia_decode_into_clears_destination_after_eof() {
        let wav = create_test_wav();
        let mut decoder = SymphoniaDecoder::new(wav.path()).unwrap();
        let mut dest = DecodedAudio {
            spec: AudioSpec {
                sample_rate: 1,
                channels: 1,
                bits_per_sample: 8,
                total_frames: Some(1),
            },
            samples: vec![0.25, -0.25, 0.5],
            frame_position: 123,
        };

        while decoder.decode_into(&mut dest).unwrap() > 0 {}

        dest.samples.extend_from_slice(&[1.0, 2.0]);
        dest.frame_position = 456;

        let frames = decoder.decode_into(&mut dest).unwrap();

        assert_eq!(frames, 0);
        assert!(decoder.is_eof());
        assert!(dest.samples.is_empty());
        assert_eq!(dest.spec, *decoder.spec());
        assert_eq!(dest.frame_position, decoder.position());
    }

    #[test]
    fn test_check_error_limit_fails_closed_after_threshold() {
        // A corrupted stream must fail with an explicit error after a bounded
        // number of consecutive decode errors, never spin forever.
        let wav = create_test_wav();
        let mut decoder = SymphoniaDecoder::new(wav.path()).unwrap();
        let mut consecutive_errors = 0u32;
        for _ in 0..49 {
            assert!(
                decoder
                    .check_error_limit(&mut consecutive_errors, "boom", "corrupted frame")
                    .is_ok()
            );
        }
        assert_eq!(consecutive_errors, 49);
        let err = decoder
            .check_error_limit(&mut consecutive_errors, "boom", "corrupted frame")
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Too many consecutive decode errors"),
            "unexpected error: {err}"
        );
        assert!(decoder.is_eof());
    }

    // Integration tests would go here with actual audio files:
    /*
    #[test]
    fn test_symphonia_decoder_with_real_files() {
        // Test with actual FLAC file
        let flac_decoder = SymphoniaDecoder::new("test_files/test.flac").unwrap();
        assert_eq!(flac_decoder.format(), AudioFormat::Flac);

        // Test with actual MP3 file
        let mp3_decoder = SymphoniaDecoder::new("test_files/test.mp3").unwrap();
        assert_eq!(mp3_decoder.format(), AudioFormat::Mp3);

        // Add more format tests...
    }
    */
}

use std::path::PathBuf;

#[test]
fn test_format_detection() {
    // Test FLAC
    assert_eq!(
        AudioFormat::from_path("test.flac").unwrap(),
        AudioFormat::Flac
    );
    assert_eq!(
        AudioFormat::from_path("test.FLAC").unwrap(),
        AudioFormat::Flac
    );

    // Test MP3
    assert_eq!(
        AudioFormat::from_path("test.mp3").unwrap(),
        AudioFormat::Mp3
    );

    // Test AAC/M4A
    assert_eq!(
        AudioFormat::from_path("test.aac").unwrap(),
        AudioFormat::Aac
    );
    assert_eq!(
        AudioFormat::from_path("test.m4a").unwrap(),
        AudioFormat::Aac
    );
    assert_eq!(
        AudioFormat::from_path("test.mp4").unwrap(),
        AudioFormat::Aac
    );

    // Test WAV
    assert_eq!(
        AudioFormat::from_path("test.wav").unwrap(),
        AudioFormat::Wav
    );

    // Test Vorbis/OGG
    assert_eq!(
        AudioFormat::from_path("test.ogg").unwrap(),
        AudioFormat::Vorbis
    );
    assert_eq!(
        AudioFormat::from_path("test.oga").unwrap(),
        AudioFormat::Vorbis
    );

    // Test WavPack
    assert_eq!(
        AudioFormat::from_path("test.wv").unwrap(),
        AudioFormat::WavPack
    );
    assert_eq!(
        AudioFormat::from_path("test.wvp").unwrap(),
        AudioFormat::WavPack
    );

    // Test AIFF
    assert_eq!(
        AudioFormat::from_path("test.aiff").unwrap(),
        AudioFormat::Aiff
    );
    assert_eq!(
        AudioFormat::from_path("test.aif").unwrap(),
        AudioFormat::Aiff
    );

    // Test recognized DSD/SACD containers
    assert_eq!(
        AudioFormat::from_path("test.dsf").unwrap(),
        AudioFormat::DsdDsf
    );
    assert_eq!(
        AudioFormat::from_path("test.dff").unwrap(),
        AudioFormat::DsdDff
    );
    assert_eq!(
        AudioFormat::from_path("test.iso").unwrap(),
        AudioFormat::SacdIso
    );

    // Test with path
    assert_eq!(
        AudioFormat::from_path(PathBuf::from("path/to/music.flac")).unwrap(),
        AudioFormat::Flac
    );

    // Test unsupported format
    assert!(AudioFormat::from_path("test.xyz").is_err());
    assert!(AudioFormat::from_path("test.opus").is_err());
    assert!(AudioFormat::from_path("test").is_err());
}

#[test]
fn test_format_properties() {
    // Test FLAC
    let flac = AudioFormat::Flac;
    assert_eq!(flac.as_str(), "FLAC");
    assert_eq!(flac.extension(), "flac");
    assert!(flac.is_lossless());

    // Test MP3
    let mp3 = AudioFormat::Mp3;
    assert_eq!(mp3.as_str(), "MP3");
    assert_eq!(mp3.extension(), "mp3");
    assert!(!mp3.is_lossless());

    // Test AAC
    let aac = AudioFormat::Aac;
    assert_eq!(aac.as_str(), "AAC");
    assert_eq!(aac.extension(), "m4a");
    assert!(!aac.is_lossless());

    let alac = AudioFormat::Alac;
    assert_eq!(alac.as_str(), "ALAC");
    assert_eq!(alac.extension(), "m4a");
    assert!(alac.is_lossless());

    // Test WAV
    let wav = AudioFormat::Wav;
    assert_eq!(wav.as_str(), "WAV");
    assert_eq!(wav.extension(), "wav");
    assert!(wav.is_lossless());

    // Test Vorbis
    let vorbis = AudioFormat::Vorbis;
    assert_eq!(vorbis.as_str(), "Vorbis");
    assert_eq!(vorbis.extension(), "ogg");
    assert!(!vorbis.is_lossless());

    // Test WavPack
    let wavpack = AudioFormat::WavPack;
    assert_eq!(wavpack.as_str(), "WavPack");
    assert_eq!(wavpack.extension(), "wv");
    assert!(wavpack.is_lossless());

    // Test AIFF
    let aiff = AudioFormat::Aiff;
    assert_eq!(aiff.as_str(), "AIFF");
    assert_eq!(aiff.extension(), "aiff");
    assert!(aiff.is_lossless());

    let dsd = AudioFormat::DsdDsf;
    assert_eq!(dsd.as_str(), "DSD DSF");
    assert_eq!(dsd.extension(), "dsf");
    assert!(dsd.is_lossless());
    assert!(dsd.is_dsd());
}

#[test]
fn test_supported_formats() {
    let formats = AudioFormat::supported_formats();
    let expected_count = if cfg!(feature = "iamf") { 9 } else { 8 };
    assert_eq!(formats.len(), expected_count);
    assert!(formats.contains(&AudioFormat::Flac));
    assert!(formats.contains(&AudioFormat::Mp3));
    assert!(formats.contains(&AudioFormat::Aac));
    assert!(formats.contains(&AudioFormat::Alac));
    assert!(formats.contains(&AudioFormat::Wav));
    assert!(formats.contains(&AudioFormat::Vorbis));
    assert!(formats.contains(&AudioFormat::WavPack));
    assert!(formats.contains(&AudioFormat::Aiff));
    assert!(!formats.contains(&AudioFormat::DsdDsf));

    let formats_string = AudioFormat::supported_formats_string();
    assert!(formats_string.contains("FLAC"));
    assert!(formats_string.contains("MP3"));
    assert!(formats_string.contains("AAC"));
    assert!(formats_string.contains("ALAC"));
    assert!(formats_string.contains("WAV"));
    assert!(formats_string.contains("Vorbis"));
    assert!(formats_string.contains("WavPack"));
    assert!(formats_string.contains("AIFF"));
    assert!(!formats_string.contains("DSD DSF"));
}

#[test]
fn test_recognized_dsd_formats_are_listed_separately() {
    let formats = AudioFormat::recognized_dsd_formats();
    assert_eq!(
        formats,
        vec![
            AudioFormat::DsdDsf,
            AudioFormat::DsdDff,
            AudioFormat::SacdIso
        ]
    );
}

#[test]
fn test_dsd_capability_surface_reports_pcm_decode_status() {
    assert_eq!(
        AudioFormat::DsdDsf.dsd_decode_capability(),
        DsdDecodeCapability::PcmDecodeAvailable
    );
    assert_eq!(
        AudioFormat::DsdDff.dsd_decode_capability(),
        DsdDecodeCapability::PcmDecodeAvailableUncompressedOnly
    );
    assert_eq!(
        AudioFormat::SacdIso.dsd_decode_capability(),
        DsdDecodeCapability::UnsupportedContainer
    );
    assert_eq!(
        AudioFormat::Flac.dsd_decode_capability(),
        DsdDecodeCapability::NotDsd
    );

    let summary = AudioFormat::dsd_capabilities_string();
    assert!(summary.contains("DSD DSF: PCM decode available"));
    assert!(summary.contains(
        "DSD DFF: PCM decode available for uncompressed DSD; compressed DST is unsupported"
    ));
    assert!(summary.contains("SACD ISO: recognized but unsupported"));
}

//! Property-based tests for `SharedAudioBuffer` ring buffer and reconfiguration invariants.

use super::SharedAudioBuffer;
use crate::encryption::AudioCipher;
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    // INVARIANT: Plaintext SharedAudioBuffer preserves exact FIFO order across arbitrary
    // write/read chunk sizes and multiple ring wrap-arounds.
    #[test]
    fn shared_audio_buffer_plaintext_fifo_across_wraparounds(
        channels in prop::sample::select(vec![1u32, 2, 4]),
        chunks in prop::collection::vec(1usize..=48, 4..20),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fifo_plain.shm");
        let mut buf = SharedAudioBuffer::create_or_open(&path, 48_000, 64, channels).unwrap();

        let mut next_val = 1u32;
        for chunk_frames in chunks {
            let n = chunk_frames * channels as usize;
            let input: Vec<f32> = (0..n)
                .map(|_| {
                    let v = (next_val as f32) * 0.001;
                    next_val += 1;
                    v
                })
                .collect();
            let written = buf.write_audio(&input);
            prop_assert_eq!(written, chunk_frames);

            let mut out = vec![0.0f32; n];
            let read = buf.read_audio(&mut out);
            prop_assert_eq!(read, chunk_frames);
            prop_assert_eq!(out, input);
        }
    }

    // INVARIANT: Encrypted SharedAudioBuffer preserves exact FIFO order across arbitrary
    // chunks and multiple ring wrap-arounds with ChaCha20-Poly1305 AEAD.
    #[test]
    fn shared_audio_buffer_encrypted_fifo_across_wraparounds(
        key in prop::array::uniform32(any::<u8>()),
        chunks in prop::collection::vec(1usize..=32, 4..12),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fifo_enc.shm");
        let mut buf = SharedAudioBuffer::create_or_open(&path, 48_000, 64, 2).unwrap();
        let cipher = AudioCipher::new(&key);

        let mut next_val = 1u32;
        for chunk_frames in chunks {
            let n = chunk_frames * 2;
            let input: Vec<f32> = (0..n)
                .map(|_| {
                    let v = (next_val as f32) * 0.001;
                    next_val += 1;
                    v
                })
                .collect();
            let written = buf.write_audio_encrypted(&input, &cipher);
            prop_assert_eq!(written, chunk_frames);

            let mut out = vec![0.0f32; n];
            let read = buf.read_audio_encrypted(&mut out, &cipher);
            prop_assert_eq!(read, chunk_frames);
            prop_assert_eq!(out, input);
        }
    }

    // INVARIANT: reconfigure_quiesced never stores zero sample_rate, buffer_frames, or channel_count,
    // and the shared-memory file remains valid for SharedAudioBuffer::open.
    #[test]
    fn shared_audio_buffer_reconfigure_preserves_valid_header(
        ops in prop::collection::vec(
            (
                prop::option::of(prop::sample::select(vec![0u32, 44_100, 48_000, 96_000])),
                prop::option::of(prop::sample::select(vec![0u32, 32, 64, 128])),
                prop::option::of(prop::sample::select(vec![0u32, 1, 2, 4])),
            ),
            1..12,
        ),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reconf.shm");
        let mut buf = SharedAudioBuffer::create_or_open(&path, 48_000, 64, 2).unwrap();

        for (sr, bf, ch) in ops {
            buf.reconfigure_quiesced(sr, bf, ch);
            prop_assert!(buf.sample_rate() > 0, "sample_rate became 0");
            prop_assert!(buf.buffer_frames() > 0, "buffer_frames became 0");
            prop_assert!(buf.channel_count() > 0, "channel_count became 0");
        }
        prop_assert!(SharedAudioBuffer::open(&path).is_ok());
    }
}

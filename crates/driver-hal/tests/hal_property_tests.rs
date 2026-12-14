//! Integration property-based tests for `driver-hal` encryption, framing, and shm parser safety.

#![cfg(target_os = "macos")]

use driver_hal::{
    AudioCipher, SharedAudioBuffer, compute_fingerprint, encrypted_to_samples, fingerprint_to_hex,
    samples_to_encrypted,
};
use proptest::prelude::*;

proptest! {
    // INVARIANT: ChaCha20-Poly1305 encrypt/decrypt round-trips exact bits,
    // rejects any single-bit tamper, wrong nonce/frame_counter, or wrong key.
    #[test]
    fn audio_cipher_roundtrip_and_tamper_detection(
        key in prop::array::uniform32(any::<u8>()),
        samples in prop::collection::vec(prop::num::f32::NORMAL | prop::num::f32::ZERO, 1..128),
        frame_counter in any::<u64>(),
        tamper_pos in any::<usize>(),
        tamper_bit in 0u8..8,
    ) {
        let cipher = AudioCipher::new(&key);
        let ct = cipher.encrypt(&samples, frame_counter);
        prop_assert_eq!(ct.len(), AudioCipher::ciphertext_size(samples.len()));

        let pt = cipher.decrypt(&ct, frame_counter).unwrap();
        prop_assert_eq!(pt.len(), samples.len());
        for (a, b) in pt.iter().zip(&samples) {
            prop_assert_eq!(a.to_bits(), b.to_bits());
        }

        // Zero-alloc encrypt_into / decrypt_into must match.
        let mut ct_buf = vec![0u8; ct.len()];
        let enc_len = cipher.encrypt_into(&samples, frame_counter, &mut ct_buf).unwrap();
        prop_assert_eq!(&ct_buf[..enc_len], &ct[..]);
        let mut pt_buf = vec![0.0f32; samples.len()];
        let dec_len = cipher.decrypt_into(&ct_buf[..enc_len], frame_counter, &mut pt_buf).unwrap();
        prop_assert_eq!(dec_len, samples.len());
        for (a, b) in pt_buf.iter().zip(&samples) {
            prop_assert_eq!(a.to_bits(), b.to_bits());
        }

        // Tampering any single bit must fail authentication.
        let mut tampered = ct.clone();
        let idx = tamper_pos % tampered.len();
        tampered[idx] ^= 1u8 << tamper_bit;
        prop_assert!(cipher.decrypt(&tampered, frame_counter).is_none());

        // Wrong frame counter must fail authentication.
        prop_assert!(cipher.decrypt(&ct, frame_counter.wrapping_add(1)).is_none());

        // Wrong key must fail authentication.
        let mut other_key = key;
        other_key[0] ^= 0xFF;
        let other_cipher = AudioCipher::new(&other_key);
        prop_assert!(other_cipher.decrypt(&ct, frame_counter).is_none());
    }

    // INVARIANT: Arbitrary ciphertext bytes never panic in AudioCipher::decrypt.
    #[test]
    fn audio_cipher_decrypt_arbitrary_bytes_no_panic(
        key in prop::array::uniform32(any::<u8>()),
        bytes in prop::collection::vec(any::<u8>(), 0..256),
        frame_counter in any::<u64>(),
    ) {
        let cipher = AudioCipher::new(&key);
        let _ = cipher.decrypt(&bytes, frame_counter);
    }

    // INVARIANT: samples_to_encrypted / encrypted_to_samples round-trip exact bits,
    // and compute_fingerprint / fingerprint_to_hex are deterministic and 16 hex chars.
    #[test]
    fn encrypted_byte_packing_and_fingerprint_invariants(
        key in prop::array::uniform32(any::<u8>()),
        bytes in prop::collection::vec(any::<u8>(), 0..128),
    ) {
        let fp = compute_fingerprint(&key);
        let hex = fingerprint_to_hex(&fp);
        prop_assert_eq!(hex.len(), 16);
        prop_assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));

        let packed = encrypted_to_samples(&bytes);
        let unpacked = samples_to_encrypted(&packed);
        prop_assert!(unpacked.len() >= bytes.len());
        prop_assert_eq!(&unpacked[..bytes.len()], &bytes[..]);
    }

    // INVARIANT: SharedAudioBuffer::open never panics on arbitrary/corrupted files.
    #[test]
    fn shared_audio_buffer_open_arbitrary_bytes_no_panic(
        bytes in prop::collection::vec(any::<u8>(), 0..512),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("corrupt.shm");
        std::fs::write(&path, &bytes).unwrap();
        let _ = SharedAudioBuffer::open(&path);
    }
}

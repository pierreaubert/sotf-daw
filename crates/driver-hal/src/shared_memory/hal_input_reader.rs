use super::consts::pre_alloc_capacity_samples;
use super::encrypted::encrypted_record_slots;
use super::encrypted::encrypted_record_total_bytes;
use super::misc::fingerprints_equal;
use super::misc::get_shared_memory_path;
use super::shared_audio_buffer::SharedAudioBuffer;
use super::shared_audio_buffer::load_initial_cipher;
use super::types::read_encrypted_with_staging;
use crate::reader_state::StagedPlaintext;
use std::sync::atomic::{AtomicU64, Ordering};

/// Reader adapter for HAL input.
///
/// The cipher is loaded once at construction. If the daemon rotates the
/// session key while we're running, the read path detects the fingerprint
/// mismatch and returns silence (RT-safe) until [`HalInputReader::reload_cipher`]
/// is invoked from a non-RT control thread.
#[derive(Default)]
pub struct HalInputReader {
    pub(super) buffer: Option<SharedAudioBuffer>,
    pub(super) cipher: Option<crate::encryption::AudioCipher>,
    pub(super) encrypted_samples_buf: Vec<f32>,
    pub(super) ciphertext_buf: Vec<u8>,
    pub(super) decrypted_record_buf: Vec<f32>,
    pub(super) pending: StagedPlaintext,
    pub(super) key_mismatch_count: AtomicU64,
}

impl HalInputReader {
    /// Create a new HAL input reader.
    ///
    /// Pre-allocates staging buffers sized for the worst-case HAL geometry
    /// so the audio path will never reallocate. If encryption is enabled at
    /// construction time, the session key is loaded once here (off the
    /// audio thread).
    #[must_use]
    pub fn new() -> Option<Self> {
        let path = get_shared_memory_path();
        log::info!("[HAL INPUT] Attempting to open SharedMemory at: {}", path.display());

        match SharedAudioBuffer::open_default() {
            Ok(buffer) => Some(Self::from_buffer(buffer)),
            Err(e) => {
                log::error!("[HAL INPUT] Failed to open SharedMemory: {e}");
                None
            }
        }
    }

    fn from_buffer(buffer: SharedAudioBuffer) -> Self {
        log::info!(
            "[HAL INPUT] SharedMemory opened: sample_rate={}, buffer_frames={}, channels={}, driver_ready={}, active={}",
            buffer.sample_rate(),
            buffer.buffer_frames(),
            buffer.channel_count(),
            buffer.driver_ready(),
            buffer.is_active()
        );

        let pre_alloc = pre_alloc_capacity_samples();
        let encrypted_slots = encrypted_record_slots(pre_alloc).unwrap_or(pre_alloc * 2);
        let ciphertext_bytes = encrypted_record_total_bytes(pre_alloc).unwrap_or(pre_alloc * 8);

        let cipher = load_initial_cipher(&buffer);

        Self {
            buffer: Some(buffer),
            cipher,
            encrypted_samples_buf: Vec::with_capacity(encrypted_slots),
            ciphertext_buf: Vec::with_capacity(ciphertext_bytes),
            decrypted_record_buf: Vec::with_capacity(pre_alloc),
            pending: StagedPlaintext::new(pre_alloc),
            key_mismatch_count: AtomicU64::new(0),
        }
    }

    /// Use the production read path with an explicitly owned legacy fixture.
    ///
    /// # Safety
    /// The harness must keep its private fixture extent fixed until this reader
    /// is dropped, and all participants must obey the audio/header protocol.
    #[cfg(feature = "swift-stress-worker")]
    pub unsafe fn new_for_fixture() -> Option<Self> {
        // SAFETY: the harness supplies the fixture lifetime/extent guarantee.
        let buffer = unsafe { SharedAudioBuffer::open_fixture(get_shared_memory_path()).ok()? };
        Some(Self::from_buffer(buffer))
    }

    /// Re-load the session key from disk and replace the cached cipher.
    ///
    /// Must be called from a non-RT thread. Audio reads return silence
    /// while the cached cipher's fingerprint disagrees with the header's
    /// — call this to recover.
    pub fn reload_cipher(&mut self) -> std::io::Result<()> {
        // Even a failed/same-key reload is an explicit session boundary.
        self.pending.invalidate();
        self.cipher = None;
        if let Some(buf) = self.buffer.as_ref() {
            let key = crate::encryption::load_session_key()?;
            let cipher = crate::encryption::AudioCipher::new(&key);
            let expected = buf.key_fingerprint();
            if fingerprints_equal(*cipher.fingerprint(), expected) {
                self.cipher = Some(cipher);
                Ok(())
            } else {
                log::warn!(
                    "[HAL INPUT] Session-key reload mismatch: header={}, loaded={}",
                    crate::fingerprint_to_hex(&expected),
                    crate::fingerprint_to_hex(cipher.fingerprint())
                );
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Loaded session key fingerprint does not match shared memory header",
                ))
            }
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "HalInputReader not connected to shared memory",
            ))
        }
    }

    /// Returns true when encrypted shared memory is active but this reader has
    /// no matching cached cipher.
    pub fn needs_cipher_reload(&self) -> bool {
        let Some(buf) = self.buffer.as_ref() else {
            return false;
        };
        if !buf.is_encrypted() {
            return false;
        }
        let header_fingerprint = buf.key_fingerprint();
        !self
            .cipher
            .as_ref()
            .is_some_and(|cipher| fingerprints_equal(*cipher.fingerprint(), header_fingerprint))
    }

    /// Check if connected to the HAL driver.
    pub fn is_connected(&self) -> bool {
        self.buffer
            .as_ref()
            .is_some_and(super::shared_audio_buffer::SharedAudioBuffer::driver_ready)
    }

    /// Check whether this reader still owns the current published mapping.
    ///
    /// Performs filesystem metadata queries and belongs on the control thread.
    /// This checks mapping identity, not producer process liveness or an atomic
    /// session epoch. A live broker attachment must be checked separately.
    pub fn backing_file_is_current(&self) -> bool {
        self.buffer
            .as_ref()
            .is_some_and(SharedAudioBuffer::backing_file_is_current)
    }

    /// Read audio samples from the HAL.
    ///
    /// Real-time safe: no filesystem I/O, no allocations, no per-call
    /// formatting. If encryption is on and the cached cipher's fingerprint
    /// no longer matches the header, returns silence.
    pub fn read(&mut self, buffer: &mut [f32]) -> usize {
        let Some(buf) = &self.buffer else {
            self.pending.invalidate();
            buffer.fill(0.0);
            return 0;
        };
        let Some(mut commit) = buf.try_read_commit() else {
            self.pending.invalidate();
            buffer.fill(0.0);
            return 0;
        };
        let identity = commit.identity();
        self.pending.observe(identity);
        if !identity.valid() {
            buffer.fill(0.0);
            return 0;
        }

        let frames = if identity.encrypted {
            let matching_cipher = self.cipher.as_ref().filter(|cipher| {
                fingerprints_equal(*cipher.fingerprint(), identity.key_fingerprint)
            });
            let Some(cipher) = matching_cipher else {
                self.pending.invalidate();
                self.key_mismatch_count.fetch_add(1, Ordering::Relaxed);
                buffer.fill(0.0);
                return 0;
            };
            read_encrypted_with_staging(
                &mut commit,
                identity,
                buffer,
                cipher,
                &mut self.encrypted_samples_buf,
                &mut self.ciphertext_buf,
                &mut self.decrypted_record_buf,
                &mut self.pending,
            )
        } else {
            // observe() already discarded encrypted leftovers.
            commit.read_audio(buffer)
        };

        if commit.identity() != identity {
            self.pending.invalidate();
            buffer.fill(0.0);
            return 0;
        }
        frames
    }

    /// Number of audio reads suppressed because the cached session key did
    /// not match the shared-memory fingerprint. This is an RT-safe counter;
    /// callers should inspect it from a control/diagnostic thread.
    pub fn key_mismatch_count(&self) -> u64 {
        self.key_mismatch_count.load(Ordering::Relaxed)
    }

    /// Get the current HAL format as `(sample_rate, channel_count, buffer_frames)`.
    ///
    /// Returns `Err` when the reader is not connected to shared memory.
    /// Prefer this over the legacy `sample_rate()`/`channel_count()`
    /// accessors which returned 0 (or formerly 48000/2) on disconnect.
    pub fn current_format(&self) -> std::io::Result<(u32, u32, u32)> {
        match self.buffer.as_ref() {
            Some(buf) => Ok((buf.sample_rate(), buf.channel_count(), buf.buffer_frames())),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "HalInputReader not connected to shared memory",
            )),
        }
    }

    /// Sample rate (returns 0 when disconnected). Prefer
    /// [`HalInputReader::current_format`].
    pub fn sample_rate(&self) -> u32 {
        self.buffer.as_ref().map_or(0, super::shared_audio_buffer::SharedAudioBuffer::sample_rate)
    }

    /// Channel count (returns 0 when disconnected). Prefer
    /// [`HalInputReader::current_format`].
    pub fn channel_count(&self) -> u32 {
        self.buffer.as_ref().map_or(0, super::shared_audio_buffer::SharedAudioBuffer::channel_count)
    }

    /// Get available frames to read.
    pub fn available_read_frames(&self) -> usize {
        let Some(buf) = &self.buffer else {
            return 0;
        };
        let Some(mut commit) = buf.try_read_commit() else {
            return 0;
        };
        let identity = commit.identity();
        if !identity.valid()
            || (identity.encrypted
                && !self.cipher.as_ref().is_some_and(|cipher| {
                    fingerprints_equal(*cipher.fingerprint(), identity.key_fingerprint)
                }))
        {
            return 0;
        }
        let available = commit
            .available_read_frames()
            .saturating_add(self.pending.remaining_frames(identity));
        if commit.identity() == identity {
            available
        } else {
            0
        }
    }
}

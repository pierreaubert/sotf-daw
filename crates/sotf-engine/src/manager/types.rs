use super::streaming_state::StreamingState;
use crate::StreamMetadata;
use crate::decoder::AudioSource;
use crate::{AudioFormat, AudioSpec};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

/// Cache for verified working sample rates per device, channel count,
/// and requested rate.
/// The verification probe (creating test streams) is expensive (~300ms per rate)
/// and can cause ALSA device locking issues if called repeatedly. Cache the result
/// so subsequent calls for the same device return immediately.
/// The requested rate is part of the key: verification prefers the requester's
/// rate, so a result verified for one request must never be served to a
/// different requested rate. A cached fallback is still reused for the same
/// request without re-probing.
pub(super) type VerifiedRateCacheKey = (Option<String>, usize, u32);

pub(super) static VERIFIED_RATE_CACHE: LazyLock<Mutex<HashMap<VerifiedRateCacheKey, u32>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Clear the verified rate cache (e.g., when the output device changes)
pub fn clear_verified_rate_cache() {
    if let Ok(mut cache) = VERIFIED_RATE_CACHE.lock() {
        cache.clear();
    }
}

pub(super) fn verified_rate_cache_key(
    output_device: Option<&str>,
    output_channels: usize,
    requested_rate: u32,
) -> VerifiedRateCacheKey {
    (
        output_device.map(|s| s.to_string()),
        output_channels,
        requested_rate,
    )
}

pub(super) fn get_cached_verified_rate(cache_key: &VerifiedRateCacheKey) -> Option<u32> {
    VERIFIED_RATE_CACHE
        .lock()
        .ok()
        .and_then(|cache| cache.get(cache_key).copied())
}

pub(super) fn cache_verified_rate(cache_key: VerifiedRateCacheKey, verified_rate: u32) {
    if let Ok(mut cache) = VERIFIED_RATE_CACHE.lock() {
        cache.insert(cache_key, verified_rate);
    }
}

/// Commands for controlling the streaming (kept for API compatibility)
#[derive(Debug, Clone)]
pub enum StreamingCommand {
    Start,
    Pause,
    Resume,
    Stop,
    SeekSeconds(f64),
}

/// Events emitted by the streaming manager (kept for API compatibility)
#[derive(Debug, Clone)]
pub enum StreamingEvent {
    StateChanged(StreamingState),
    EndOfStream,
    Error(String),
    /// Decoder seamlessly transitioned to a new source (gapless playback).
    /// Contains the new audio source.
    GaplessTransition(crate::decoder::AudioSource),
    /// Live stream metadata changed (ICY/content-type/bitrate).
    StreamMetadataChanged(Option<StreamMetadata>),
    /// Output hardware nominal sample rate changed externally (e.g. DAC switched
    /// from 44.1 kHz to 96 kHz). Callers should reconfigure playback at this
    /// sample rate so decoding resamples cleanly instead of fighting the DAC.
    OutputSampleRateChanged(u32),
}

/// Information about the currently loaded audio file
#[derive(Debug, Clone)]
pub struct AudioFileInfo {
    pub path: PathBuf,
    pub source: AudioSource,
    pub format: AudioFormat,
    pub spec: AudioSpec,
    pub duration_seconds: Option<f64>,
}

use super::super::output_dither::{DitheredFromF32, TpdfDither};
use super::super::volume_ramp::ensure_callback_ftz;
use super::apply::{apply_volume_clamp, apply_volume_meter_clamp_and_dither};
use super::playback_state::PlaybackState;
use super::playback_state::read_ring_buffer;
use cpal::traits::DeviceTrait;
use cpal::{Device, SampleFormat, Stream, StreamConfig};
use rtrb::Consumer;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

// Engine-owned counterpart to `cpal_sink::build`: this path adds playback
// recovery state and output metering. Keep the callback's ring accounting,
// gain ramp, clamp, and dither contracts aligned with the public CpalSink.

/// Copy error code recorded by the cpal stream-error callback.
///
/// The callback runs on the driver thread, so it must not format, log, or
/// send events. It maps the cpal error to this code and records it in the
/// playback state; the runtime thread formats and surfaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum StreamErrorCode {
    DeviceBusy,
    DeviceChanged,
    DeviceNotAvailable,
    HostUnavailable,
    InvalidInput,
    PermissionDenied,
    RealtimeDenied,
    ResourceExhausted,
    StreamInvalidated,
    UnsupportedConfig,
    UnsupportedOperation,
    Xrun,
    BackendError,
    Other,
    /// A cpal error kind added after this code was written.
    UnknownFuture,
}

impl StreamErrorCode {
    /// Map a cpal stream error to its code. Every current `ErrorKind`
    /// variant has an explicit arm; the last arm exists only because
    /// `ErrorKind` is `#[non_exhaustive]`.
    pub(super) fn from_cpal_error(err: &cpal::Error) -> Self {
        match err.kind() {
            cpal::ErrorKind::DeviceBusy => Self::DeviceBusy,
            cpal::ErrorKind::DeviceChanged => Self::DeviceChanged,
            cpal::ErrorKind::DeviceNotAvailable => Self::DeviceNotAvailable,
            cpal::ErrorKind::HostUnavailable => Self::HostUnavailable,
            cpal::ErrorKind::InvalidInput => Self::InvalidInput,
            cpal::ErrorKind::PermissionDenied => Self::PermissionDenied,
            cpal::ErrorKind::RealtimeDenied => Self::RealtimeDenied,
            cpal::ErrorKind::ResourceExhausted => Self::ResourceExhausted,
            cpal::ErrorKind::StreamInvalidated => Self::StreamInvalidated,
            cpal::ErrorKind::UnsupportedConfig => Self::UnsupportedConfig,
            cpal::ErrorKind::UnsupportedOperation => Self::UnsupportedOperation,
            cpal::ErrorKind::Xrun => Self::Xrun,
            cpal::ErrorKind::BackendError => Self::BackendError,
            cpal::ErrorKind::Other => Self::Other,
            _unknown_kind => Self::UnknownFuture,
        }
    }

    /// Slot encoding: 0 means no error recorded, else discriminant + 1.
    pub(super) fn slot(self) -> u32 {
        self as u32 + 1
    }

    pub(super) fn from_slot(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::DeviceBusy),
            2 => Some(Self::DeviceChanged),
            3 => Some(Self::DeviceNotAvailable),
            4 => Some(Self::HostUnavailable),
            5 => Some(Self::InvalidInput),
            6 => Some(Self::PermissionDenied),
            7 => Some(Self::RealtimeDenied),
            8 => Some(Self::ResourceExhausted),
            9 => Some(Self::StreamInvalidated),
            10 => Some(Self::UnsupportedConfig),
            11 => Some(Self::UnsupportedOperation),
            12 => Some(Self::Xrun),
            13 => Some(Self::BackendError),
            14 => Some(Self::Other),
            15 => Some(Self::UnknownFuture),
            _ => None,
        }
    }
}

impl Display for StreamErrorCode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::DeviceBusy => "device busy",
            Self::DeviceChanged => "device changed",
            Self::DeviceNotAvailable => "device not available",
            Self::HostUnavailable => "host unavailable",
            Self::InvalidInput => "invalid input",
            Self::PermissionDenied => "permission denied",
            Self::RealtimeDenied => "realtime denied",
            Self::ResourceExhausted => "resource exhausted",
            Self::StreamInvalidated => "stream invalidated",
            Self::UnsupportedConfig => "unsupported config",
            Self::UnsupportedOperation => "unsupported operation",
            Self::Xrun => "buffer underrun or overrun",
            Self::BackendError => "backend error",
            Self::Other => "other error",
            Self::UnknownFuture => "unknown future cpal error kind",
        };
        f.write_str(text)
    }
}

/// One drained stream error: latest code, cumulative total, cumulative drops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StreamErrorSnapshot {
    pub(super) code: StreamErrorCode,
    pub(super) total: u64,
    pub(super) dropped: u64,
}

/// Record a stream error for the runtime thread. Lock-free and
/// allocation-free; safe to call from the cpal error callback.
///
/// Non-fatal conditions are routed to their own lock-free counters rather than
/// `stream_error_count` so they never clobber a fatal error code, never
/// allocate diagnostic warnings on the playback hot path, and never trigger a
/// destructive stream teardown/rebuild:
/// - `Xrun` (e.g. `CoreAudio` `kAudioDeviceProcessorOverload`) increments
///   `underrun_count`; the stream remains alive and delivering callbacks.
/// - `RealtimeDenied` sets `realtime_denied` for one-time advisory logging.
///
/// Fatal errors recorded before the previous one drained overwrite it and
/// count as dropped.
pub(super) fn record_stream_error(state: &PlaybackState, code: StreamErrorCode) {
    match code {
        StreamErrorCode::Xrun => {
            state.underrun_count.fetch_add(1, Ordering::Relaxed);
            return;
        }
        StreamErrorCode::RealtimeDenied => {
            state.realtime_denied.store(true, Ordering::Release);
            return;
        }
        _ => {}
    }
    let total = state.stream_error_count.load(Ordering::Relaxed);
    let consumed = state.stream_error_consumed.load(Ordering::Relaxed);
    if total > consumed {
        state.stream_error_dropped.fetch_add(1, Ordering::Relaxed);
    }
    state
        .stream_error_code
        .store(code.slot(), Ordering::Release);
    state.stream_error_count.fetch_add(1, Ordering::Release);
}

/// Drain the latest recorded stream error, if any. Non-RT threads only.
pub(super) fn take_stream_error(state: &PlaybackState) -> Option<StreamErrorSnapshot> {
    let total = state.stream_error_count.load(Ordering::Acquire);
    if total == state.stream_error_consumed.load(Ordering::Relaxed) {
        return None;
    }
    let code = StreamErrorCode::from_slot(state.stream_error_code.load(Ordering::Acquire))?;
    state.stream_error_consumed.store(total, Ordering::Release);
    Some(StreamErrorSnapshot {
        code,
        total,
        dropped: state.stream_error_dropped.load(Ordering::Relaxed),
    })
}

/// Initialize the rate limiter's `OnceLock` clock on the control thread,
/// so a later rate-limited log never initializes it anywhere else.
fn warm_rate_limit_clock() {
    static GATE: AtomicU64 = AtomicU64::new(0);
    let _ = crate::rate_limit::allow(&GATE, 0);
}

/// Build the cpal output stream with the specified sample format.
/// Internal pipeline stays f32; conversion to the hardware format happens
/// only at the final output boundary.
pub(super) fn build_output_stream(
    device: &Device,
    config: &StreamConfig,
    state: Arc<PlaybackState>,
    event_tx: super::super::EventSender,
    consumer: Consumer<f32>,
    sample_format: SampleFormat,
) -> Result<Stream, String> {
    warm_rate_limit_clock();
    match sample_format {
        SampleFormat::F32 => build_output_stream_f32(device, config, state, event_tx, consumer),
        SampleFormat::I32 => {
            build_output_stream_int::<i32>(device, config, state, event_tx, consumer)
        }
        SampleFormat::I16 => {
            build_output_stream_int::<i16>(device, config, state, event_tx, consumer)
        }
        SampleFormat::U32 => {
            build_output_stream_int::<u32>(device, config, state, event_tx, consumer)
        }
        SampleFormat::U16 => {
            build_output_stream_int::<u16>(device, config, state, event_tx, consumer)
        }
        _ => Err(format!("Unsupported sample format: {sample_format:?}")),
    }
}

/// Build f32 output stream (direct path, no format conversion).
pub(super) fn build_output_stream_f32(
    device: &Device,
    config: &StreamConfig,
    state: Arc<PlaybackState>,
    _event_tx: super::super::EventSender,
    mut consumer: Consumer<f32>,
) -> Result<Stream, String> {
    let state_clone = Arc::clone(&state);
    let error_state = Arc::clone(&state);
    let capacity = state.capacity;
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate;

    let stream = device
        .build_output_stream(
            *config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                ensure_callback_ftz();
                state_clone
                    .output_callback_active
                    .store(true, Ordering::Release);
                state_clone.callback_count.fetch_add(1, Ordering::Relaxed);
                read_ring_buffer(&mut consumer, data, data.len(), &state_clone, capacity);
                apply_volume_clamp(data, &state_clone, channels, sample_rate);
                state_clone
                    .output_callback_active
                    .store(false, Ordering::Release);
            },
            move |err| {
                record_stream_error(&error_state, StreamErrorCode::from_cpal_error(&err));
            },
            None,
        )
        .map_err(|e| format!("Failed to build output stream: {e}"))?;

    Ok(stream)
}

/// Build integer output stream (I16 or I32). Reads f32 from ring buffer
/// into a pre-allocated scratch buffer, applies volume/clamp, then converts
/// to the target integer type.
pub(super) fn build_output_stream_int<T>(
    device: &Device,
    config: &StreamConfig,
    state: Arc<PlaybackState>,
    _event_tx: super::super::EventSender,
    mut consumer: Consumer<f32>,
) -> Result<Stream, String>
where
    T: DitheredFromF32,
{
    let state_clone = Arc::clone(&state);
    let error_state = Arc::clone(&state);
    let capacity = state.capacity;
    let channels = config.channels as usize;
    let sample_rate = config.sample_rate;

    // Pre-allocate scratch buffer (captured by closure, no alloc in callback).
    // 16384 samples covers typical callbacks (256–4096). Process in chunks if larger.
    let scratch_frames = 16_384usize.div_ceil(channels.max(1));
    let mut scratch = vec![0.0f32; scratch_frames * channels.max(1)];
    let mut dither = TpdfDither::new(0x706c_6179_6261_636b);

    let stream = device
        .build_output_stream(
            *config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                ensure_callback_ftz();
                state_clone
                    .output_callback_active
                    .store(true, Ordering::Release);
                state_clone.callback_count.fetch_add(1, Ordering::Relaxed);
                let requested = data.len();

                // Process in chunks if callback is larger than scratch buffer
                let mut offset = 0;
                while offset < requested {
                    let chunk_len = (requested - offset).min(scratch.len());
                    read_ring_buffer(
                        &mut consumer,
                        &mut scratch[..chunk_len],
                        chunk_len,
                        &state_clone,
                        capacity,
                    );
                    apply_volume_meter_clamp_and_dither(
                        &mut scratch[..chunk_len],
                        &mut data[offset..offset + chunk_len],
                        &state_clone,
                        channels,
                        sample_rate,
                        &mut dither,
                    );
                    offset += chunk_len;
                }
                state_clone
                    .output_callback_active
                    .store(false, Ordering::Release);
            },
            move |err| {
                record_stream_error(&error_state, StreamErrorCode::from_cpal_error(&err));
            },
            None,
        )
        .map_err(|e| format!("Failed to build output stream: {e}"))?;

    Ok(stream)
}
